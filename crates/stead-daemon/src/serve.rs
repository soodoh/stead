//! `steady serve`: Steady in the foreground. It is the one entry point under systemd,
//! launchd, a container and `steady start`.

use std::fmt;
use std::io;
use std::ops::ControlFlow;
use std::os::unix::net::UnixStream;
use std::panic::resume_unwind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use stead_protocol::Timestamp;
use stead_protocol::handshake::Build;
use tracing::level_filters::LevelFilter;

use crate::build;
use crate::connections::{Clock, OpenConnections, Sessions};
use crate::database::{self, Database};
use crate::listener::{self, ConnectionHandler};
use crate::lock::{InstanceLock, LockError};
use crate::logging;
use crate::paths::{Paths, effective_uid};
use crate::session::{Requests, SteadyRequests};
use crate::startup::{self, Recovery};

/// `steady serve`'s exit code when another Steady holds the single-instance lock.
/// `stead`'s auto-start treats it as "already running" (EX_TEMPFAIL in sysexits).
pub const ALREADY_RUNNING_EXIT_CODE: u8 = 75;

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
    pub fn exit_code(&self) -> u8 {
        match self {
            ServeError::AlreadyRunning => ALREADY_RUNNING_EXIT_CODE,
            ServeError::Failed(..) => 1,
        }
    }
}

fn failed(context: &str) -> impl FnOnce(io::Error) -> ServeError + '_ {
    move |error| ServeError::Failed(context.to_owned(), error)
}

/// How a Steady runs, apart from where. `steady serve` uses the default.
pub struct Options {
    /// The build it says it is, which a client's must match.
    pub build: Build,
    /// Its clock.
    pub clock: Clock,
    /// The mutating requests it answers.
    pub requests: Arc<dyn Requests>,
    /// The migrations that make its database's schema.
    pub migrations: Vec<&'static str>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            build: build::current(),
            clock: Arc::new(system_time),
            requests: Arc::new(SteadyRequests),
            migrations: database::MIGRATIONS.to_vec(),
        }
    }
}

fn system_time() -> Timestamp {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis());
    i64::try_from(millis)
        .ok()
        .and_then(Timestamp::from_unix_millis)
        .expect("the system clock is before the year 10000")
}

/// Makes Steady's directories at `paths` and takes the single-instance lock, which must be
/// held as long as Steady runs.
pub fn acquire(paths: &Paths) -> Result<InstanceLock, ServeError> {
    paths
        .prepare()
        .map_err(failed("prepare Steady's directories"))?;
    match InstanceLock::acquire(&paths.lock()) {
        Ok(lock) => Ok(lock),
        Err(LockError::AlreadyRunning) => Err(ServeError::AlreadyRunning),
        Err(LockError::Io(error)) => Err(failed("take the single-instance lock")(error)),
    }
}

/// Runs Steady in the foreground at `paths`: it makes the directories, takes the
/// single-instance lock, starts the log, then runs the recovery start, whose last phase
/// accepts connections until Steady exits.
pub fn serve(paths: &Paths) -> Result<(), ServeError> {
    let lock = acquire(paths)?;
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
    let mut steady = Steady::new(paths.clone(), lock, Options::default());
    startup::run(&mut steady).map_err(failed("start"))
}

/// Runs the same recovery start as [`serve`] on a thread of this process, and returns once
/// Steady accepts connections. It leaves the log to the caller. Steady's own tests use it,
/// to drive a real Steady through `stead-client`.
pub fn start_in_process(
    paths: &Paths,
    lock: InstanceLock,
    options: Options,
) -> Result<RunningSteady, ServeError> {
    let mut steady = Steady::new(paths.clone(), lock, options);
    let (listening, listens) = mpsc::channel();
    steady.listening = Some(listening);
    let stopping = Arc::clone(&steady.stopping);
    let thread = thread::Builder::new()
        .name("steady".to_owned())
        .spawn(move || startup::run(&mut steady))
        .map_err(failed("start"))?;
    // The sender is dropped without a message when the start fails.
    if listens.recv().is_ok() {
        return Ok(RunningSteady {
            socket: paths.socket(),
            stopping,
            thread: Some(thread),
        });
    }
    let error = match thread.join() {
        Ok(Ok(())) => io::Error::other("Steady stopped before it accepted connections"),
        Ok(Err(error)) => error,
        Err(panic) => resume_unwind(panic),
    };
    Err(failed("start")(error))
}

/// A Steady that [`start_in_process`] started. Dropping it stops that Steady: it closes every
/// connection, then the database, then releases the single-instance lock.
pub struct RunningSteady {
    socket: PathBuf,
    stopping: Arc<AtomicBool>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl Drop for RunningSteady {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        // Accepting blocks, so a connection has to wake it.
        if UnixStream::connect(&self.socket).is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

/// Steady's recovery start, and what each phase leaves for the ones after it. Until the
/// settings, holders and Threads land, only opening the database and accepting do anything.
struct Steady {
    // Fields drop in order, so the database closes before the lock is released.
    database: Option<Arc<Database>>,
    connections: OpenConnections,
    paths: Paths,
    options: Options,
    /// Told once connections are accepted.
    listening: Option<Sender<()>>,
    stopping: Arc<AtomicBool>,
    _lock: InstanceLock,
}

impl Steady {
    fn new(paths: Paths, lock: InstanceLock, options: Options) -> Self {
        Self {
            database: None,
            connections: OpenConnections::default(),
            paths,
            options,
            listening: None,
            stopping: Arc::default(),
            _lock: lock,
        }
    }
}

impl Recovery for Steady {
    fn open_database(&mut self) -> io::Result<()> {
        let connections = self.connections.clone();
        let database = Database::open(
            &self.paths.database(),
            &self.paths.progress_note(),
            &self.options.migrations,
            (self.options.clock)(),
            move |thread_ids| connections.logs_changed(thread_ids),
        )
        .map_err(io::Error::other)?;
        self.database = Some(Arc::new(database));
        Ok(())
    }

    fn accept(&mut self) -> io::Result<()> {
        let database = self.database.as_ref().expect("the database is open");
        let mut handler = Handler {
            sessions: Sessions::new(
                self.options.build.clone(),
                Arc::clone(&self.options.clock),
                Arc::clone(&self.options.requests),
                Arc::clone(database),
                self.connections.clone(),
            ),
            stopping: Arc::clone(&self.stopping),
        };
        let socket = self.paths.socket();
        let listener = listener::bind(&socket)?;
        tracing::info!(socket = %socket.display(), "listening");
        if let Some(listening) = self.listening.take() {
            let _ = listening.send(());
        }
        listener::serve(&listener, effective_uid(), &mut handler)
    }
}

/// Runs a session on each admitted connection, until Steady is stopping.
struct Handler {
    sessions: Sessions,
    stopping: Arc<AtomicBool>,
}

impl ConnectionHandler for Handler {
    fn handle(&mut self, stream: UnixStream) -> ControlFlow<()> {
        if self.stopping.load(Ordering::SeqCst) {
            return ControlFlow::Break(());
        }
        tracing::debug!("connection admitted");
        if let Err(error) = self.sessions.start(stream) {
            tracing::error!(%error, "cannot serve a connection");
        }
        ControlFlow::Continue(())
    }
}
