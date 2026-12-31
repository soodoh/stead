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
use std::thread;
use std::time::{Duration, Instant};

use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection};
use stead_protocol::Ulid;
use stead_protocol::handshake::{Build, ClientKind};
use stead_protocol::notification::CLICKS_CAPABILITY;

pub use error::{ConnectError, format_build, format_rejection, rejection_exit_status};
pub use launcher::{
    ALREADY_RUNNING_EXIT_CODE, ProcessSteadyLauncher, StartOutput, StartSpawnError, SteadyLauncher,
    resolve_steady_binary,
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

struct ManagedClient {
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
                        // Try once immediately after `steady start` returns; if the socket
                        // is not yet accepting, let `stead-client`'s interruptible backoff
                        // handle further retries so dropping `Client` never blocks.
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
