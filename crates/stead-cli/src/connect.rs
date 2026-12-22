//! Connecting to Environments over `stead-client`, auto-starting and restarting the
//! local Steady, and formatting handshake rejections.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvError, RecvTimeoutError, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection};
use stead_protocol::Ulid;
use stead_protocol::handshake::{Build, ClientKind, RejectReason, Upgrade};

use crate::build;
use crate::cli::{AutoStartPolicy, ExitStatus};

/// Default timeout while retrying connection to Steady after running `steady start`.
pub const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(10);

/// Exit code `steady` uses when another Steady already holds the single-instance lock
/// (`EX_TEMPFAIL`), treated by auto-start as success alongside exit code 0.
pub const ALREADY_RUNNING_EXIT_CODE: i32 = 75;

/// Number of failed reconnect attempts after a connected local Steady dies before
/// `connect` runs auto-start again.
pub const RECONNECT_AUTO_START_AFTER_FAILURES: usize = 2;

/// Name of the Steady daemon binary.
const STEADY_BIN_NAME: &str = "steady";

/// Which Environment a connection or event belongs to.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EnvironmentName {
    /// The local Steady on this machine.
    Local,
    /// A named remote Environment (M3).
    Named(String),
}

impl EnvironmentName {
    /// Resolves a `--env` CLI flag value into an [`EnvironmentName`].
    ///
    /// `None`, empty string, or `"local"` selects [`EnvironmentName::Local`].
    pub fn from_flag(flag: Option<&str>) -> Self {
        match flag {
            None | Some("") | Some("local") => Self::Local,
            Some(name) => Self::Named(name.to_owned()),
        }
    }

    /// Returns `true` for the local Environment.
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }
}

impl fmt::Display for EnvironmentName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local => f.write_str("local"),
            Self::Named(name) => f.write_str(name),
        }
    }
}

/// One client state event tagged with the Environment that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentEvent {
    /// The Environment this event belongs to.
    pub environment: EnvironmentName,
    /// The underlying protocol client event.
    pub event: ClientEvent,
}

/// Resolves the local Steady's Unix socket path via `stead-client`, respecting
/// `STEAD_HOME`, `$XDG_RUNTIME_DIR`, and the `TMPDIR` fallback.
pub fn local_socket_path() -> PathBuf {
    stead_client::local_socket_path()
}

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
    current_exe_override: Option<PathBuf>,
    path_env_override: Option<OsString>,
    env_overrides: Vec<(OsString, OsString)>,
    env_removals: Vec<OsString>,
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
            ..Self::default()
        }
    }

    /// Overrides the `current_exe` path used when resolving a sibling `steady` binary.
    pub fn with_current_exe(mut self, path: PathBuf) -> Self {
        self.current_exe_override = Some(path);
        self
    }

    /// Overrides the `PATH` searched when no sibling `steady` exists.
    pub fn with_path_env(mut self, path_env: impl Into<OsString>) -> Self {
        self.path_env_override = Some(path_env.into());
        self
    }

    /// Sets an environment variable on the spawned `steady start` child process.
    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.env_overrides.push((key.into(), value.into()));
        self
    }

    /// Removes an environment variable from the spawned `steady start` child process.
    pub fn env_remove(mut self, key: impl Into<OsString>) -> Self {
        self.env_removals.push(key.into());
        self
    }

    /// Resolves the `steady` binary path that [`start_steady`](Self::start_steady) will run.
    pub fn resolved_path(&self) -> PathBuf {
        if let Some(path) = &self.explicit_path {
            return path.clone();
        }
        let current_exe = self
            .current_exe_override
            .clone()
            .or_else(|| std::env::current_exe().ok());
        let path_env = self
            .path_env_override
            .clone()
            .or_else(|| std::env::var_os("PATH"));
        resolve_steady_binary(current_exe.as_deref(), path_env.as_deref())
    }
}

impl SteadyLauncher for ProcessSteadyLauncher {
    fn start_steady(&mut self) -> Result<StartOutput, StartSpawnError> {
        let path = self.resolved_path();
        let mut command = Command::new(&path);
        command
            .arg("start")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for key in &self.env_removals {
            command.env_remove(key);
        }
        for (key, value) in &self.env_overrides {
            command.env(key, value);
        }
        let output = command.output().map_err(|source| StartSpawnError {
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

/// Configuration for connecting to the local Environment.
pub struct LocalConnectConfig {
    /// Protocol handshake identity.
    pub client_config: ClientConfig,
    /// Unix socket path for the local Steady.
    pub socket_path: PathBuf,
    /// Whether connecting or reconnecting may auto-start Steady.
    pub auto_start: AutoStartPolicy,
    /// Maximum duration to retry connecting after `steady start`.
    pub start_timeout: Duration,
    /// Backoff schedule while retrying connection after `steady start`.
    pub start_retry_backoff: Backoff,
    /// Backoff schedule `stead-client` uses when reconnecting a dropped connection.
    pub reconnect_backoff: Backoff,
    /// Number of failed reconnect attempts before triggering auto-start again.
    pub restart_after_failures: usize,
    /// Launcher used to execute `steady start`.
    pub launcher: Box<dyn SteadyLauncher>,
}

impl LocalConnectConfig {
    /// Default configuration resolved from this process's environment and build identity.
    pub fn from_env() -> Self {
        Self {
            client_config: ClientConfig::local(build::current(), ClientKind::Stead),
            socket_path: local_socket_path(),
            auto_start: AutoStartPolicy::AutoStart,
            start_timeout: DEFAULT_START_TIMEOUT,
            start_retry_backoff: Backoff {
                initial: Duration::from_millis(25),
                max: Duration::from_millis(500),
            },
            reconnect_backoff: Backoff::default(),
            restart_after_failures: RECONNECT_AUTO_START_AFTER_FAILURES,
            launcher: Box::new(ProcessSteadyLauncher::new()),
        }
    }

    /// Sets the Unix socket path to connect to.
    pub fn with_socket_path(mut self, socket_path: PathBuf) -> Self {
        self.socket_path = socket_path;
        self
    }

    /// Sets the auto-start policy.
    pub fn with_auto_start(mut self, auto_start: AutoStartPolicy) -> Self {
        self.auto_start = auto_start;
        self
    }

    /// Sets the protocol client configuration.
    pub fn with_client_config(mut self, client_config: ClientConfig) -> Self {
        self.client_config = client_config;
        self
    }

    /// Sets the retry timeout after running `steady start`.
    pub fn with_start_timeout(mut self, timeout: Duration) -> Self {
        self.start_timeout = timeout;
        self
    }

    /// Sets the backoff schedule used while retrying connection after `steady start`.
    pub fn with_start_retry_backoff(mut self, backoff: Backoff) -> Self {
        self.start_retry_backoff = backoff;
        self
    }

    /// Sets the backoff schedule `stead-client` uses when reconnecting.
    pub fn with_reconnect_backoff(mut self, backoff: Backoff) -> Self {
        self.reconnect_backoff = backoff;
        self
    }

    /// Sets the launcher used to execute `steady start`.
    pub fn with_launcher(mut self, launcher: impl SteadyLauncher) -> Self {
        self.launcher = Box::new(launcher);
        self
    }
}

/// Why connecting to Steady failed.
#[derive(Debug)]
pub enum ConnectError {
    /// Steady was unreachable and auto-start was disabled, or a non-retryable I/O error
    /// occurred while dialing the socket.
    Unreachable {
        /// The socket path tried.
        socket_path: PathBuf,
        /// The underlying OS error.
        source: io::Error,
    },
    /// Spawning `steady start` failed.
    StartSpawnFailed {
        /// The `steady` binary path tried.
        steady_path: PathBuf,
        /// The socket path being connected to.
        socket_path: PathBuf,
        /// The underlying OS error.
        source: io::Error,
    },
    /// `steady start` exited with an error status (neither 0 nor 75).
    StartFailed {
        /// The `steady` binary path tried.
        steady_path: PathBuf,
        /// The socket path being connected to.
        socket_path: PathBuf,
        /// Process exit code, or `None` if terminated by a signal.
        status_code: Option<i32>,
        /// Captured standard error from `steady start`.
        stderr: String,
    },
    /// `steady start` returned success/already-running, but the socket did not accept
    /// within the retry timeout.
    StartTimedOut {
        /// The `steady` binary path tried.
        steady_path: PathBuf,
        /// The socket path tried.
        socket_path: PathBuf,
        /// How long connection retries ran.
        timeout: Duration,
        /// Captured standard error from `steady start`.
        stderr: String,
        /// The last socket connect error observed.
        last_error: io::Error,
    },
    /// Steady refused the client during the protocol handshake.
    Rejected {
        /// The Environment that rejected the client.
        environment: EnvironmentName,
        /// The rejection reason sent by Steady.
        reason: Box<RejectReason>,
        /// This `stead` binary's build identity.
        client_build: Box<Build>,
    },
    /// The socket connected, but the protocol handshake did not finish within the timeout.
    HandshakeTimedOut {
        /// The Environment being connected to.
        environment: EnvironmentName,
        /// The socket path tried.
        socket_path: PathBuf,
        /// How long the client waited for `welcome`.
        timeout: Duration,
    },
}

impl ConnectError {
    /// Maps this error to the frozen CLI exit-code contract.
    pub fn exit_status(&self) -> ExitStatus {
        match self {
            Self::Unreachable { .. }
            | Self::StartSpawnFailed { .. }
            | Self::StartFailed { .. }
            | Self::StartTimedOut { .. }
            | Self::HandshakeTimedOut { .. } => ExitStatus::SteadyUnreachable,
            Self::Rejected { reason, .. } => rejection_exit_status(reason),
        }
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable {
                socket_path,
                source,
            } => write!(
                f,
                "Steady isn't running at {}: {source}",
                socket_path.display()
            ),
            Self::StartSpawnFailed {
                steady_path,
                socket_path,
                source,
            } => write!(
                f,
                "failed to start Steady using {} (for {}): {source}",
                steady_path.display(),
                socket_path.display()
            ),
            Self::StartFailed {
                steady_path,
                socket_path,
                status_code,
                stderr,
            } => {
                let status = status_code.map_or_else(
                    || "terminated by signal".to_owned(),
                    |code| format!("exit status {code}"),
                );
                let stderr = stderr.trim();
                if stderr.is_empty() {
                    write!(
                        f,
                        "failed to start Steady using {} ({status}) for {}",
                        steady_path.display(),
                        socket_path.display()
                    )
                } else {
                    write!(
                        f,
                        "failed to start Steady using {} ({status}) for {}: {stderr}",
                        steady_path.display(),
                        socket_path.display()
                    )
                }
            }
            Self::StartTimedOut {
                steady_path,
                socket_path,
                timeout,
                stderr,
                last_error,
            } => {
                let stderr = stderr.trim();
                if stderr.is_empty() {
                    write!(
                        f,
                        "failed to connect to Steady at {} after starting {} within {:.1}s: {last_error}",
                        socket_path.display(),
                        steady_path.display(),
                        timeout.as_secs_f64()
                    )
                } else {
                    write!(
                        f,
                        "failed to connect to Steady at {} after starting {} within {:.1}s: {last_error} (steady stderr: {stderr})",
                        socket_path.display(),
                        steady_path.display(),
                        timeout.as_secs_f64()
                    )
                }
            }
            Self::Rejected {
                environment,
                reason,
                client_build,
            } => f.write_str(&format_rejection(
                reason,
                client_build,
                environment.is_local(),
            )),
            Self::HandshakeTimedOut {
                environment,
                socket_path,
                timeout,
            } => write!(
                f,
                "timed out waiting for handshake from {environment} Steady at {} after {:.1}s",
                socket_path.display(),
                timeout.as_secs_f64()
            ),
        }
    }
}

impl std::error::Error for ConnectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unreachable { source, .. } | Self::StartSpawnFailed { source, .. } => {
                Some(source)
            }
            Self::StartTimedOut { last_error, .. } => Some(last_error),
            Self::StartFailed { .. } | Self::Rejected { .. } | Self::HandshakeTimedOut { .. } => {
                None
            }
        }
    }
}

/// Formats a [`Build`] for user-facing version mismatch messages.
pub fn format_build(build: &Build) -> String {
    let short_sha: String = build.git_sha.chars().take(8).collect();
    if short_sha.is_empty() {
        build.version.clone()
    } else {
        format!("{} ({short_sha})", build.version)
    }
}

/// Maps a protocol handshake [`RejectReason`] to the frozen CLI exit-code contract.
pub const fn rejection_exit_status(reason: &RejectReason) -> ExitStatus {
    match reason {
        RejectReason::BuildMismatch { .. } | RejectReason::MajorMismatch => {
            ExitStatus::VersionMismatch
        }
        RejectReason::AuthFailed | RejectReason::LocalAuthNotAllowed => {
            ExitStatus::UsageOrRequestError
        }
    }
}

/// Formats a protocol handshake [`RejectReason`] for display to the user.
pub fn format_rejection(reason: &RejectReason, client_build: &Build, is_local: bool) -> String {
    match reason {
        RejectReason::BuildMismatch {
            server_build,
            upgrade,
        } => {
            let server = format_build(server_build);
            let client = format_build(client_build);
            match upgrade {
                Upgrade::Client => {
                    format!("upgrade stead: Steady runs {server}, this stead is {client}")
                }
                Upgrade::Server => {
                    format!("upgrade Steady: Steady runs {server}, this stead is {client}")
                }
                Upgrade::Either if is_local => format!(
                    "build mismatch: Steady runs {server}, this stead is {client}; run `stead steady restart` to switch Steady to this build"
                ),
                Upgrade::Either => format!(
                    "build mismatch: Steady runs {server}, this stead is {client}; upgrade either side so both run the same build"
                ),
            }
        }
        RejectReason::MajorMismatch => {
            "protocol major version mismatch between stead and Steady; upgrade stead or Steady"
                .to_owned()
        }
        RejectReason::AuthFailed => "authentication failed when connecting to Steady".to_owned(),
        RejectReason::LocalAuthNotAllowed => {
            "local authentication is not allowed on this Route".to_owned()
        }
    }
}

struct ManagedClient {
    client: Client,
    client_build: Build,
    socket_path: PathBuf,
}

/// Active connections to one or more Environments, exposing a stream of
/// [`EnvironmentEvent`]s per Environment.
pub struct Connections {
    clients: BTreeMap<EnvironmentName, ManagedClient>,
}

/// A borrowed stream of [`EnvironmentEvent`]s across all connected Environments.
pub struct EnvironmentEvents<'a> {
    connections: &'a Connections,
}

impl EnvironmentEvents<'_> {
    /// Returns the next available event without blocking.
    pub fn try_recv(&self) -> Result<EnvironmentEvent, TryRecvError> {
        let mut all_disconnected = true;
        for (environment, managed) in &self.connections.clients {
            match managed.client.events().try_recv() {
                Ok(event) => {
                    return Ok(EnvironmentEvent {
                        environment: environment.clone(),
                        event,
                    });
                }
                Err(TryRecvError::Empty) => {
                    all_disconnected = false;
                }
                Err(TryRecvError::Disconnected) => {}
            }
        }
        if all_disconnected {
            Err(TryRecvError::Disconnected)
        } else {
            Err(TryRecvError::Empty)
        }
    }

    /// Blocks until the next event arrives from any connected Environment.
    pub fn recv(&self) -> Result<EnvironmentEvent, RecvError> {
        if self.connections.clients.len() == 1 {
            let (environment, managed) = self
                .connections
                .clients
                .iter()
                .next()
                .expect("checked length is 1");
            return managed
                .client
                .events()
                .recv()
                .map(|event| EnvironmentEvent {
                    environment: environment.clone(),
                    event,
                });
        }
        loop {
            match self.try_recv() {
                Ok(event) => return Ok(event),
                Err(TryRecvError::Disconnected) => return Err(RecvError),
                Err(TryRecvError::Empty) => thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    /// Blocks up to `timeout` waiting for the next event from any connected Environment.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<EnvironmentEvent, RecvTimeoutError> {
        if self.connections.clients.len() == 1 {
            let (environment, managed) = self
                .connections
                .clients
                .iter()
                .next()
                .expect("checked length is 1");
            return managed
                .client
                .events()
                .recv_timeout(timeout)
                .map(|event| EnvironmentEvent {
                    environment: environment.clone(),
                    event,
                });
        }
        let deadline = Instant::now() + timeout;
        loop {
            match self.try_recv() {
                Ok(event) => return Ok(event),
                Err(TryRecvError::Disconnected) => return Err(RecvTimeoutError::Disconnected),
                Err(TryRecvError::Empty) => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(RecvTimeoutError::Timeout);
                    }
                    let sleep_for =
                        Duration::from_millis(5).min(deadline.saturating_duration_since(now));
                    thread::sleep(sleep_for);
                }
            }
        }
    }
}

impl Iterator for EnvironmentEvents<'_> {
    type Item = EnvironmentEvent;

    fn next(&mut self) -> Option<Self::Item> {
        self.recv().ok()
    }
}

impl Connections {
    /// Connects to the local Environment using `config`.
    ///
    /// When `config.auto_start` permits it and the socket is missing or refuses the
    /// connection, this executes `steady start`, treats exit code 0 or 75 as success,
    /// and retries connecting with backoff for up to `config.start_timeout`.
    ///
    /// Once connected, if the local Steady later dies, `stead-client` reconnects with
    /// backoff and `connect` triggers `steady start` again after
    /// `config.restart_after_failures` (default 2) failed reconnect attempts.
    pub fn connect_local(mut config: LocalConnectConfig) -> Result<Self, ConnectError> {
        let initial_stream = connect_initial_stream(&mut config)?;
        let client_build = config.client_config.build.clone();
        let socket_path = config.socket_path.clone();

        let mut dialer = LocalDialer {
            initial_stream: Some(initial_stream),
            socket_path: config.socket_path,
            auto_start: config.auto_start,
            launcher: config.launcher,
            consecutive_failures: 0,
            restart_after_failures: config.restart_after_failures.max(1),
        };

        let client =
            Client::with_dialer(config.client_config, config.reconnect_backoff, move || {
                dialer.dial()
            });

        let mut clients = BTreeMap::new();
        clients.insert(
            EnvironmentName::Local,
            ManagedClient {
                client,
                client_build,
                socket_path,
            },
        );
        Ok(Self { clients })
    }

    /// Returns the stream of [`EnvironmentEvent`]s across connected Environments.
    pub fn events(&self) -> EnvironmentEvents<'_> {
        EnvironmentEvents { connections: self }
    }

    /// Returns the underlying `stead-client` [`Client`] for `environment`, if connected.
    pub fn client(&self, environment: &EnvironmentName) -> Option<&Client> {
        self.clients.get(environment).map(|managed| &managed.client)
    }

    /// Returns the underlying `stead-client` [`Client`] for the local Environment.
    pub fn local(&self) -> Option<&Client> {
        self.client(&EnvironmentName::Local)
    }

    /// Waits up to `timeout` for `environment` to complete the protocol handshake.
    ///
    /// Returns the Environment's [`Ulid`] on `welcome`, or [`ConnectError::Rejected`] on
    /// `rejected`, or [`ConnectError::HandshakeTimedOut`] if `timeout` elapses first.
    pub fn wait_connected(
        &self,
        environment: &EnvironmentName,
        timeout: Duration,
    ) -> Result<Ulid, ConnectError> {
        let managed = self
            .clients
            .get(environment)
            .ok_or_else(|| ConnectError::Unreachable {
                socket_path: local_socket_path(),
                source: io::Error::new(
                    io::ErrorKind::NotConnected,
                    format!("environment '{environment}' is not configured"),
                ),
            })?;

        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match managed.client.events().recv_timeout(remaining) {
                Ok(ClientEvent::Connected { environment_id }) => return Ok(environment_id),
                Ok(ClientEvent::Rejected { reason }) => {
                    return Err(ConnectError::Rejected {
                        environment: environment.clone(),
                        reason: Box::new(reason),
                        client_build: Box::new(managed.client_build.clone()),
                    });
                }
                Ok(_) => {
                    if Instant::now() >= deadline {
                        return Err(ConnectError::HandshakeTimedOut {
                            environment: environment.clone(),
                            socket_path: managed.socket_path.clone(),
                            timeout,
                        });
                    }
                }
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    return Err(ConnectError::HandshakeTimedOut {
                        environment: environment.clone(),
                        socket_path: managed.socket_path.clone(),
                        timeout,
                    });
                }
            }
        }
    }
}

struct LocalDialer {
    initial_stream: Option<UnixStream>,
    socket_path: PathBuf,
    auto_start: AutoStartPolicy,
    launcher: Box<dyn SteadyLauncher>,
    consecutive_failures: usize,
    restart_after_failures: usize,
}

impl LocalDialer {
    fn dial(&mut self) -> io::Result<Connection> {
        if let Some(stream) = self.initial_stream.take() {
            self.consecutive_failures = 0;
            return Connection::unix(stream);
        }
        match UnixStream::connect(&self.socket_path) {
            Ok(stream) => {
                self.consecutive_failures = 0;
                Connection::unix(stream)
            }
            Err(error) => {
                if self.auto_start.allows_auto_start() && is_auto_start_trigger(&error) {
                    self.consecutive_failures += 1;
                    if self.consecutive_failures >= self.restart_after_failures {
                        self.consecutive_failures = 0;
                        if let Ok(output) = self.launcher.start_steady()
                            && output.is_success()
                            && let Ok(stream) = UnixStream::connect(&self.socket_path)
                        {
                            return Connection::unix(stream);
                        }
                    }
                }
                Err(error)
            }
        }
    }
}

fn connect_initial_stream(config: &mut LocalConnectConfig) -> Result<UnixStream, ConnectError> {
    match UnixStream::connect(&config.socket_path) {
        Ok(stream) => Ok(stream),
        Err(error) if is_auto_start_trigger(&error) && config.auto_start.allows_auto_start() => {
            let start =
                config
                    .launcher
                    .start_steady()
                    .map_err(|err| ConnectError::StartSpawnFailed {
                        steady_path: err.path,
                        socket_path: config.socket_path.clone(),
                        source: err.source,
                    })?;
            if !start.is_success() {
                return Err(ConnectError::StartFailed {
                    steady_path: start.path,
                    socket_path: config.socket_path.clone(),
                    status_code: start.status_code,
                    stderr: start.stderr,
                });
            }
            retry_connect_with_backoff(
                &config.socket_path,
                &start.path,
                &start.stderr,
                config.start_timeout,
                config.start_retry_backoff,
            )
        }
        Err(source) => Err(ConnectError::Unreachable {
            socket_path: config.socket_path.clone(),
            source,
        }),
    }
}

fn retry_connect_with_backoff(
    socket_path: &Path,
    steady_path: &Path,
    stderr: &str,
    timeout: Duration,
    backoff: Backoff,
) -> Result<UnixStream, ConnectError> {
    let deadline = Instant::now() + timeout;
    let mut wait = backoff.initial;
    loop {
        match UnixStream::connect(socket_path) {
            Ok(stream) => return Ok(stream),
            Err(error) if is_retryable_connect_error(&error) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(ConnectError::StartTimedOut {
                        steady_path: steady_path.to_path_buf(),
                        socket_path: socket_path.to_path_buf(),
                        timeout,
                        stderr: stderr.to_owned(),
                        last_error: error,
                    });
                }
                let sleep_for = wait.min(deadline.saturating_duration_since(now));
                if !sleep_for.is_zero() {
                    thread::sleep(sleep_for);
                }
                wait = wait.saturating_mul(2).min(backoff.max);
            }
            Err(source) => {
                return Err(ConnectError::Unreachable {
                    socket_path: socket_path.to_path_buf(),
                    source,
                });
            }
        }
    }
}

fn is_auto_start_trigger(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

fn is_retryable_connect_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn scratch_dir(name: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sc-unit-{name}-{}-{}",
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
    fn environment_name_defaults_to_local() {
        assert_eq!(EnvironmentName::from_flag(None), EnvironmentName::Local);
        assert_eq!(EnvironmentName::from_flag(Some("")), EnvironmentName::Local);
        assert_eq!(
            EnvironmentName::from_flag(Some("local")),
            EnvironmentName::Local
        );
        assert_eq!(
            EnvironmentName::from_flag(Some("vps")),
            EnvironmentName::Named("vps".to_owned())
        );
        assert!(EnvironmentName::Local.is_local());
        assert!(!EnvironmentName::Named("vps".to_owned()).is_local());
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

    #[test]
    fn build_mismatch_formats_and_exit_codes_follow_spec() {
        let client = Build {
            version: "0.1.0".to_owned(),
            git_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        };
        let newer_server = Build {
            version: "0.2.0".to_owned(),
            git_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
        };
        let same_ver_diff_sha = Build {
            version: "0.1.0".to_owned(),
            git_sha: "cccccccccccccccccccccccccccccccccccccccc".to_owned(),
        };

        let upgrade_client = RejectReason::BuildMismatch {
            server_build: newer_server,
            upgrade: Upgrade::Client,
        };
        assert_eq!(
            rejection_exit_status(&upgrade_client),
            ExitStatus::VersionMismatch
        );
        assert_eq!(
            format_rejection(&upgrade_client, &client, true),
            "upgrade stead: Steady runs 0.2.0 (bbbbbbbb), this stead is 0.1.0 (aaaaaaaa)"
        );

        let same_version = RejectReason::BuildMismatch {
            server_build: same_ver_diff_sha,
            upgrade: Upgrade::Either,
        };
        assert_eq!(
            rejection_exit_status(&same_version),
            ExitStatus::VersionMismatch
        );
        let msg = format_rejection(&same_version, &client, true);
        assert!(msg.contains("stead steady restart"), "{msg}");
        assert!(msg.contains("0.1.0 (cccccccc)"), "{msg}");
        assert!(msg.contains("0.1.0 (aaaaaaaa)"), "{msg}");

        let remote_same = format_rejection(&same_version, &client, false);
        assert!(
            !remote_same.contains("stead steady restart"),
            "{remote_same}"
        );
        assert!(remote_same.contains("upgrade either side"), "{remote_same}");

        assert_eq!(
            rejection_exit_status(&RejectReason::MajorMismatch),
            ExitStatus::VersionMismatch
        );
        assert_eq!(
            rejection_exit_status(&RejectReason::AuthFailed),
            ExitStatus::UsageOrRequestError
        );
        assert_eq!(
            rejection_exit_status(&RejectReason::LocalAuthNotAllowed),
            ExitStatus::UsageOrRequestError
        );
    }
}
