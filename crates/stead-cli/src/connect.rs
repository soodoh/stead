//! Connecting to Environments over `stead-client`, auto-starting and restarting the
//! local Steady, and formatting handshake rejections.

mod error;
mod launcher;

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{RecvError, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection, RouteDialer};
use stead_protocol::handshake::{Build, ClientKind};
use stead_protocol::notification::CLICKS_CAPABILITY;
use stead_protocol::{CloseReason, Ulid};

pub use error::{ConnectError, format_build, format_rejection, rejection_exit_status};
pub use launcher::{
    ALREADY_RUNNING_EXIT_CODE, ProcessSteadyLauncher, StartOutput, StartSpawnError, SteadyLauncher,
    resolve_steady_binary, steady_beside_stead,
};
pub use stead_client::local_socket_path;

use crate::build;
use crate::cli::AutoStartPolicy;

/// Default timeout while retrying connection to Steady after running `steady start`.
pub const DEFAULT_START_TIMEOUT: Duration = Duration::from_secs(10);

/// Number of failed reconnect attempts after a connected local Steady dies before
/// `connect` runs auto-start again.
pub const RECONNECT_AUTO_START_AFTER_FAILURES: usize = 2;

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
    /// `None` or `"local"` selects [`EnvironmentName::Local`].
    pub fn from_flag(flag: Option<&str>) -> Self {
        match flag {
            None | Some("local") => Self::Local,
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

    /// Advertises [`CLICKS_CAPABILITY`] in `hello.capabilities` so Steady delivers live and
    /// buffered notification clicks to this client. Only the interactive TUI should call this;
    /// one-off CLI commands omit it so they never consume a buffered click.
    pub fn with_notification_clicks(mut self) -> Self {
        self.client_config
            .capabilities
            .insert(CLICKS_CAPABILITY.to_owned());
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

/// What the dialer does when the local Steady doesn't answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WhenUnanswered {
    /// Start it once that has happened a few times, since it can only have died.
    #[default]
    StartIfDead,
    /// Only wait, since it said that it stopped on request.
    Wait,
    /// Start it at once, since the user asked for it.
    StartNow,
}

/// What the app and the dialer, which runs on the client's thread, share about the local Steady.
#[derive(Debug, Default)]
struct LocalSteady {
    when_unanswered: WhenUnanswered,
    /// Why starting it failed, when the user asked for it, until the app takes it.
    failure: Option<String>,
}

fn lock(steady: &Mutex<LocalSteady>) -> MutexGuard<'_, LocalSteady> {
    steady.lock().unwrap_or_else(PoisonError::into_inner)
}

struct ManagedClient {
    steady: Arc<Mutex<LocalSteady>>,
    client: Client,
    client_build: Build,
    socket_path: PathBuf,
}

/// Active connections to Environments, exposing a stream of [`EnvironmentEvent`]s per
/// Environment.
pub struct Connections {
    clients: BTreeMap<EnvironmentName, ManagedClient>,
}

/// A borrowed stream of [`EnvironmentEvent`]s across connected Environments.
pub struct EnvironmentEvents<'a> {
    connections: &'a Connections,
}

impl EnvironmentEvents<'_> {
    /// Returns the sole connected Environment in M1.
    fn single_client(&self) -> Option<(&EnvironmentName, &ManagedClient)> {
        self.connections.clients.iter().next()
    }

    /// Returns the next available event without blocking.
    pub fn try_recv(&self) -> Result<EnvironmentEvent, TryRecvError> {
        let Some((environment, managed)) = self.single_client() else {
            return Err(TryRecvError::Disconnected);
        };
        managed
            .client
            .events()
            .try_recv()
            .map(|event| EnvironmentEvent {
                environment: environment.clone(),
                event,
            })
    }

    /// Blocks until the next event arrives from a connected Environment.
    pub fn recv(&self) -> Result<EnvironmentEvent, RecvError> {
        let Some((environment, managed)) = self.single_client() else {
            return Err(RecvError);
        };
        managed
            .client
            .events()
            .recv()
            .map(|event| EnvironmentEvent {
                environment: environment.clone(),
                event,
            })
    }

    /// Blocks up to `timeout` waiting for the next event from a connected Environment.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<EnvironmentEvent, RecvTimeoutError> {
        let Some((environment, managed)) = self.single_client() else {
            return Err(RecvTimeoutError::Disconnected);
        };
        managed
            .client
            .events()
            .recv_timeout(timeout)
            .map(|event| EnvironmentEvent {
                environment: environment.clone(),
                event,
            })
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
    ///
    /// A Steady that closes the connection as `stopped_on_request` is not dead: `connect` goes on
    /// reconnecting, but doesn't start it until [`start_steady`](Self::start_steady), or until
    /// one that came back by other means has been connected to and has died.
    pub fn connect_local(mut config: LocalConnectConfig) -> Result<Self, ConnectError> {
        let initial_stream = connect_initial_stream(&mut config)?;
        let client_build = config.client_config.build.clone();
        let socket_path = config.socket_path.clone();

        let steady = Arc::new(Mutex::new(LocalSteady::default()));
        let mut dialer = LocalDialer {
            steady: Arc::clone(&steady),
            initial_stream: Some(initial_stream),
            socket_path: config.socket_path,
            auto_start: config.auto_start,
            launcher: config.launcher,
            consecutive_failures: 0,
            restart_after_failures: config.restart_after_failures.max(1),
        };

        let observed = Arc::clone(&steady);
        let mut was_connected = false;
        let route = RouteDialer::new("", move || dialer.dial()).with_observer(move |event| {
            match event {
                // Only of a Steady that this client has been connected to. A new command that finds
                // one on its way out starts it, as every new command does.
                ClientEvent::Closed {
                    reason: CloseReason::StoppedOnRequest,
                } if was_connected => {
                    let mut steady = lock(&observed);
                    // Asked for while it was still on its way out, it is started once it is gone.
                    if steady.when_unanswered != WhenUnanswered::StartNow {
                        steady.when_unanswered = WhenUnanswered::Wait;
                    }
                }
                // Not once the socket accepts, which that of a Steady on its way out may.
                ClientEvent::Connected { .. } => {
                    was_connected = true;
                    *lock(&observed) = LocalSteady::default();
                }
                _ => {}
            }
        });
        let client = Client::with_routes(
            config.client_config,
            config.reconnect_backoff,
            None,
            vec![route],
        );

        let mut clients = BTreeMap::new();
        clients.insert(
            EnvironmentName::Local,
            ManagedClient {
                steady,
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

    /// Starts the local Steady that stopped on request, because the user asked for it. It does
    /// nothing while Steady isn't stopped.
    pub fn start_steady(&self) {
        let Some(managed) = self.clients.get(&EnvironmentName::Local) else {
            return;
        };
        let mut steady = lock(&managed.steady);
        if steady.when_unanswered == WhenUnanswered::Wait {
            *steady = LocalSteady {
                when_unanswered: WhenUnanswered::StartNow,
                failure: None,
            };
            drop(steady);
            managed.client.dial_now();
        }
    }

    /// Why the last [`start_steady`](Self::start_steady) failed, once. Steady is then still
    /// stopped.
    pub fn take_start_failure(&self) -> Option<String> {
        let managed = self.clients.get(&EnvironmentName::Local)?;
        lock(&managed.steady).failure.take()
    }

    /// Returns the underlying `stead-client` [`Client`] for the local Environment.
    pub fn local(&self) -> Option<&Client> {
        self.client(&EnvironmentName::Local)
    }

    /// Waits up to `timeout` for `environment` to complete the protocol handshake.
    ///
    /// Returns the Environment's [`Ulid`] on `welcome`, [`ConnectError::Rejected`] on
    /// `rejected`, [`ConnectError::NotConfigured`] if `environment` is absent, or
    /// [`ConnectError::HandshakeTimedOut`] if `timeout` elapses first.
    pub fn wait_connected(
        &self,
        environment: &EnvironmentName,
        timeout: Duration,
    ) -> Result<Ulid, ConnectError> {
        let managed = self
            .clients
            .get(environment)
            .ok_or_else(|| ConnectError::NotConfigured {
                environment: environment.clone(),
            })?;

        let timed_out = || ConnectError::HandshakeTimedOut {
            environment: environment.clone(),
            socket_path: managed.socket_path.clone(),
            timeout,
        };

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
                Ok(_) if Instant::now() < deadline => {}
                Ok(_) | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                    return Err(timed_out());
                }
            }
        }
    }
}

struct LocalDialer {
    steady: Arc<Mutex<LocalSteady>>,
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
                    let when_unanswered = lock(&self.steady).when_unanswered;
                    match when_unanswered {
                        WhenUnanswered::StartIfDead => {
                            self.consecutive_failures += 1;
                            if self.consecutive_failures >= self.restart_after_failures {
                                self.consecutive_failures = 0;
                                if let Ok(output) = self.launcher.start_steady()
                                    && let Some(connection) = self.connect_to_started(&output)
                                {
                                    return connection;
                                }
                            }
                        }
                        WhenUnanswered::Wait => self.consecutive_failures = 0,
                        WhenUnanswered::StartNow => {
                            if let Some(connection) = self.start_as_asked() {
                                return connection;
                            }
                        }
                    }
                }
                Err(error)
            }
        }
    }

    /// Tries once, right after `steady start` returns. If the socket is not yet accepting,
    /// `stead-client`'s interruptible backoff handles further retries, so dropping `Client` never
    /// blocks.
    fn connect_to_started(&self, start: &StartOutput) -> Option<io::Result<Connection>> {
        if !start.is_success() {
            return None;
        }
        let stream = UnixStream::connect(&self.socket_path).ok()?;
        Some(Connection::unix(stream))
    }

    fn start_as_asked(&mut self) -> Option<io::Result<Connection>> {
        self.consecutive_failures = 0;
        let start = self.launcher.start_steady();
        let failure = match &start {
            Ok(output) if output.is_success() => None,
            Ok(output) => Some((&output.path, output.stderr.trim().to_owned())),
            Err(error) => Some((&error.path, error.source.to_string())),
        };
        let mut steady = lock(&self.steady);
        if let Some((path, why)) = failure {
            *steady = LocalSteady {
                when_unanswered: WhenUnanswered::Wait,
                failure: Some(format!("`{} start` failed: {why}", path.display())),
            };
            return None;
        }
        steady.when_unanswered = WhenUnanswered::StartIfDead;
        drop(steady);
        self.connect_to_started(&start.ok()?)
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
            retry_connect_with_backoff(config, &start)
        }
        Err(source) => Err(ConnectError::Unreachable {
            socket_path: config.socket_path.clone(),
            source,
        }),
    }
}

fn retry_connect_with_backoff(
    config: &LocalConnectConfig,
    start: &StartOutput,
) -> Result<UnixStream, ConnectError> {
    let deadline = Instant::now() + config.start_timeout;
    let mut wait = config.start_retry_backoff.initial;
    loop {
        match UnixStream::connect(&config.socket_path) {
            Ok(stream) => return Ok(stream),
            Err(error) if is_retryable_connect_error(&error) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(ConnectError::StartTimedOut {
                        steady_path: start.path.clone(),
                        socket_path: config.socket_path.clone(),
                        timeout: config.start_timeout,
                        stderr: start.stderr.clone(),
                        last_error: error,
                    });
                }
                let sleep_for = wait.min(deadline.saturating_duration_since(now));
                if !sleep_for.is_zero() {
                    thread::sleep(sleep_for);
                }
                wait = wait.saturating_mul(2).min(config.start_retry_backoff.max);
            }
            Err(source) => {
                return Err(ConnectError::Unreachable {
                    socket_path: config.socket_path.clone(),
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

    #[test]
    fn environment_name_defaults_to_local() {
        assert_eq!(EnvironmentName::from_flag(None), EnvironmentName::Local);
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
}
