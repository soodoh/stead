//! Integration tests for `stead_cli::connect`: auto-start, concurrent "already running"
//! startup, retry failure reporting, reconnect-after-crash restart, no-auto-start policy,
//! and protocol build-mismatch rejections.

mod common;

use std::fs;
use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::fake_steady::stopped_on_request;
use common::{ENVIRONMENT_ID, FakeSteady, Scratch, wait_for, write_script};
use stead_cli::cli::{AutoStartPolicy, ExitStatus};
use stead_cli::connect::{
    ALREADY_RUNNING_EXIT_CODE, ConnectError, Connections, EnvironmentEvent, EnvironmentName,
    LocalConnectConfig, ProcessSteadyLauncher, StartOutput, StartSpawnError, SteadyLauncher,
};
use stead_client::{Backoff, ClientConfig, ClientEvent};
use stead_protocol::handshake::{Build, ClientKind};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::{CloseReason, Ulid};

fn test_build(version: &str, sha: &str) -> Build {
    Build {
        version: version.to_owned(),
        git_sha: sha.to_owned(),
    }
}

fn matching_build() -> Build {
    test_build("0.1.0", "1111111111111111111111111111111111111111")
}

struct CallbackLauncher<F> {
    calls: Arc<AtomicUsize>,
    callback: F,
}

impl<F> CallbackLauncher<F>
where
    F: FnMut(usize) -> Result<StartOutput, StartSpawnError> + Send + 'static,
{
    fn new(calls: Arc<AtomicUsize>, callback: F) -> Self {
        Self { calls, callback }
    }
}

impl<F> SteadyLauncher for CallbackLauncher<F>
where
    F: FnMut(usize) -> Result<StartOutput, StartSpawnError> + Send + 'static,
{
    fn start_steady(&mut self) -> Result<StartOutput, StartSpawnError> {
        let call_num = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        (self.callback)(call_num)
    }
}

fn next_event(connections: &Connections) -> EnvironmentEvent {
    connections
        .events()
        .recv_timeout(Duration::from_secs(5))
        .expect("receive environment event")
}

#[test]
fn auto_starts_on_missing_socket_and_emits_environment_events() {
    let scratch = Scratch::new("autostart-missing");
    let socket = scratch.socket();
    let calls = Arc::new(AtomicUsize::new(0));
    let steady_slot: Arc<Mutex<Option<FakeSteady>>> = Arc::new(Mutex::new(None));

    let launcher = {
        let socket = socket.clone();
        let steady_slot = Arc::clone(&steady_slot);
        CallbackLauncher::new(Arc::clone(&calls), move |_| {
            *steady_slot.lock().unwrap() =
                Some(FakeSteady::listen(socket.clone(), matching_build()));
            Ok(StartOutput {
                path: PathBuf::from("/fake/steady"),
                status_code: Some(0),
                stderr: String::new(),
            })
        })
    };

    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
        .with_socket_path(socket)
        .with_launcher(launcher);

    let connections = Connections::connect_local(config).expect("auto-start connects");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let env_id: Ulid = ENVIRONMENT_ID.parse().unwrap();
    assert_eq!(
        next_event(&connections),
        EnvironmentEvent {
            environment: EnvironmentName::Local,
            event: ClientEvent::Connected {
                environment_id: env_id,
            },
        }
    );

    let ping = connections.local().unwrap().request(RequestBody::Ping);
    assert_eq!(
        next_event(&connections),
        EnvironmentEvent {
            environment: EnvironmentName::Local,
            event: ClientEvent::Response {
                request_id: ping,
                outcome: Outcome::Result(ResponseBody::Pong),
            },
        }
    );

    drop(connections);
    drop(steady_slot.lock().unwrap().take());
}

#[test]
fn auto_starts_on_refused_stale_socket() {
    let scratch = Scratch::new("autostart-refused");
    let socket = scratch.socket();
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    // Create and immediately drop a listener so a stale socket file exists (ECONNREFUSED).
    drop(UnixListener::bind(&socket).unwrap());
    assert!(socket.exists());

    let calls = Arc::new(AtomicUsize::new(0));
    let steady_slot: Arc<Mutex<Option<FakeSteady>>> = Arc::new(Mutex::new(None));
    let launcher = {
        let socket = socket.clone();
        let steady_slot = Arc::clone(&steady_slot);
        CallbackLauncher::new(Arc::clone(&calls), move |_| {
            *steady_slot.lock().unwrap() =
                Some(FakeSteady::listen(socket.clone(), matching_build()));
            Ok(StartOutput {
                path: PathBuf::from("/fake/steady"),
                status_code: Some(0),
                stderr: String::new(),
            })
        })
    };

    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
        .with_socket_path(socket)
        .with_launcher(launcher);

    let connections = Connections::connect_local(config).expect("auto-start replaces stale socket");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let env_id = connections
        .wait_connected(&EnvironmentName::Local, Duration::from_secs(5))
        .expect("handshake succeeds");
    assert_eq!(env_id, ENVIRONMENT_ID.parse().unwrap());

    drop(connections);
    drop(steady_slot.lock().unwrap().take());
}

fn assert_concurrent_startup_succeeds(name: &str, already_running_code: i32) {
    let scratch = Scratch::new(name);
    let socket = scratch.socket();
    let steady_slot: Arc<Mutex<Option<FakeSteady>>> = Arc::new(Mutex::new(None));
    let start_counter = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(2));

    let handles: Vec<_> = (0..2)
        .map(|_| {
            let socket = socket.clone();
            let steady_slot = Arc::clone(&steady_slot);
            let start_counter = Arc::clone(&start_counter);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let calls = Arc::new(AtomicUsize::new(0));
                let launcher_socket = socket.clone();
                let launcher = CallbackLauncher::new(calls, move |_| {
                    barrier.wait();
                    let seq = start_counter.fetch_add(1, Ordering::SeqCst);
                    if seq == 0 {
                        // Winner starts Steady after a short delay so the loser exercises
                        // retry-with-backoff after receiving "already running".
                        let socket_bg = launcher_socket.clone();
                        let slot_bg = Arc::clone(&steady_slot);
                        thread::spawn(move || {
                            thread::sleep(Duration::from_millis(50));
                            *slot_bg.lock().unwrap() =
                                Some(FakeSteady::listen(socket_bg, matching_build()));
                        });
                        Ok(StartOutput {
                            path: PathBuf::from("/fake/steady"),
                            status_code: Some(0),
                            stderr: String::new(),
                        })
                    } else {
                        Ok(StartOutput {
                            path: PathBuf::from("/fake/steady"),
                            status_code: Some(already_running_code),
                            stderr: "steady: already running\n".to_owned(),
                        })
                    }
                });

                let config = LocalConnectConfig::from_env()
                    .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
                    .with_socket_path(socket)
                    .with_start_timeout(Duration::from_secs(5))
                    .with_start_retry_backoff(Backoff {
                        initial: Duration::from_millis(15),
                        max: Duration::from_millis(50),
                    })
                    .with_launcher(launcher);

                let connections = Connections::connect_local(config).expect("connect succeeds");
                let env_id = connections
                    .wait_connected(&EnvironmentName::Local, Duration::from_secs(5))
                    .expect("handshake succeeds");
                assert_eq!(env_id, ENVIRONMENT_ID.parse().unwrap());
                let ping = connections.local().unwrap().request(RequestBody::Ping);
                assert_eq!(
                    next_event(&connections).event,
                    ClientEvent::Response {
                        request_id: ping,
                        outcome: Outcome::Result(ResponseBody::Pong),
                    }
                );
            })
        })
        .collect();

    for handle in handles {
        handle.join().unwrap();
    }
    drop(steady_slot.lock().unwrap().take());
}

#[test]
fn concurrent_already_running_startups_both_succeed_with_backoff() {
    assert_concurrent_startup_succeeds("concurrent-start-75", ALREADY_RUNNING_EXIT_CODE);
    assert_concurrent_startup_succeeds("concurrent-start-0", 0);
}

#[test]
fn missing_steady_binary_reports_path_tried() {
    let scratch = Scratch::new("missing-bin");
    let missing_bin = scratch.root.join("does-not-exist/steady");
    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
        .with_socket_path(scratch.socket())
        .with_launcher(ProcessSteadyLauncher::with_binary(missing_bin.clone()));

    let error = match Connections::connect_local(config) {
        Ok(_) => panic!("expected spawn failure"),
        Err(error) => error,
    };
    assert_eq!(error.exit_status(), ExitStatus::SteadyUnreachable);
    assert!(
        matches!(error, ConnectError::StartSpawnFailed { .. }),
        "{error}"
    );
    let message = error.to_string();
    assert!(
        message.contains(&missing_bin.display().to_string()),
        "{message}"
    );
}

#[test]
fn retry_timeout_reports_steady_path_and_stderr() {
    let scratch = Scratch::new("retry-timeout");
    let fake_steady = scratch.root.join("bin/steady");
    write_script(
        &fake_steady,
        "#!/bin/sh\necho 'steady: socket never bound' >&2\nexit 0\n",
    );

    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
        .with_socket_path(scratch.socket())
        .with_start_timeout(Duration::from_millis(120))
        .with_start_retry_backoff(Backoff {
            initial: Duration::from_millis(20),
            max: Duration::from_millis(40),
        })
        .with_launcher(ProcessSteadyLauncher::with_binary(fake_steady.clone()));

    let error = match Connections::connect_local(config) {
        Ok(_) => panic!("expected retry timeout"),
        Err(error) => error,
    };
    assert_eq!(error.exit_status(), ExitStatus::SteadyUnreachable);
    assert!(
        matches!(error, ConnectError::StartTimedOut { .. }),
        "{error}"
    );
    let message = error.to_string();
    assert!(
        message.contains(&fake_steady.display().to_string()),
        "{message}"
    );
    assert!(message.contains("steady: socket never bound"), "{message}");
    assert!(
        message.contains(&scratch.socket().display().to_string()),
        "{message}"
    );
}

#[test]
fn start_failure_reports_steady_path_and_stderr() {
    let scratch = Scratch::new("start-failure");
    let fake_steady = scratch.root.join("bin/steady");
    write_script(
        &fake_steady,
        "#!/bin/sh\necho 'steady: cannot lock STEAD_HOME' >&2\nexit 1\n",
    );

    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
        .with_socket_path(scratch.socket())
        .with_launcher(ProcessSteadyLauncher::with_binary(fake_steady.clone()));

    let error = match Connections::connect_local(config) {
        Ok(_) => panic!("expected start failure"),
        Err(error) => error,
    };
    assert_eq!(error.exit_status(), ExitStatus::SteadyUnreachable);
    assert!(
        matches!(
            error,
            ConnectError::StartFailed {
                status_code: Some(1),
                ..
            }
        ),
        "{error}"
    );
    let message = error.to_string();
    assert!(
        message.contains(&fake_steady.display().to_string()),
        "{message}"
    );
    assert!(
        message.contains("steady: cannot lock STEAD_HOME"),
        "{message}"
    );
}

#[test]
fn reconnect_after_crash_triggers_auto_start_after_two_failed_attempts() {
    let scratch = Scratch::new("reconnect-crash");
    let socket = scratch.socket();
    let first_steady = FakeSteady::listen(socket.clone(), matching_build());
    let restarted_steady: Arc<Mutex<Option<FakeSteady>>> = Arc::new(Mutex::new(None));
    let launcher_calls = Arc::new(AtomicUsize::new(0));

    let launcher = {
        let socket = socket.clone();
        let restarted_steady = Arc::clone(&restarted_steady);
        CallbackLauncher::new(Arc::clone(&launcher_calls), move |_| {
            *restarted_steady.lock().unwrap() =
                Some(FakeSteady::listen(socket.clone(), matching_build()));
            Ok(StartOutput {
                path: PathBuf::from("/fake/steady"),
                status_code: Some(0),
                stderr: String::new(),
            })
        })
    };

    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
        .with_socket_path(socket)
        .with_reconnect_backoff(Backoff {
            initial: Duration::from_millis(25),
            max: Duration::from_millis(50),
        })
        .with_launcher(launcher);

    let connections = Connections::connect_local(config).expect("initial connect");
    let env_id: Ulid = ENVIRONMENT_ID.parse().unwrap();
    assert_eq!(
        next_event(&connections).event,
        ClientEvent::Connected {
            environment_id: env_id,
        }
    );
    assert_eq!(launcher_calls.load(Ordering::SeqCst), 0);

    // Kill the running Steady and leave no listener.
    drop(first_steady);

    assert_eq!(next_event(&connections).event, ClientEvent::Disconnected);
    assert_eq!(
        next_event(&connections).event,
        ClientEvent::Connected {
            environment_id: env_id,
        }
    );
    assert_eq!(launcher_calls.load(Ordering::SeqCst), 1);

    let ping = connections.local().unwrap().request(RequestBody::Ping);
    assert_eq!(
        next_event(&connections).event,
        ClientEvent::Response {
            request_id: ping,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );

    drop(connections);
    drop(restarted_steady.lock().unwrap().take());
}

#[test]
fn reconnect_waits_for_two_failed_attempts_before_auto_starting() {
    // Steady must come back between the first and the second reconnect attempt. The waits are
    // long so that a loaded machine can oversleep and still bring it back in time. One that
    // wakes the test too late even so shows nothing about auto-start, so the test then tries
    // again with longer waits.
    let restarted_in_time = [500, 2000]
        .into_iter()
        .any(|millis| restart_between_reconnect_attempts(Duration::from_millis(millis)));
    assert!(
        restarted_in_time,
        "the machine is too slow to restart Steady between two reconnect attempts"
    );
}

/// Restarts Steady by hand after the first failed reconnect attempt, and asserts that
/// nothing auto-started it. Returns `false`, having asserted nothing about auto-start, when
/// Steady may have come back only after the second attempt.
fn restart_between_reconnect_attempts(initial_wait: Duration) -> bool {
    let scratch = Scratch::new("reconnect-grace");
    let socket = scratch.socket();
    let first_steady = FakeSteady::listen(socket.clone(), matching_build());
    let launcher_calls = Arc::new(AtomicUsize::new(0));

    let launcher = CallbackLauncher::new(Arc::clone(&launcher_calls), |_| {
        Ok(StartOutput {
            path: PathBuf::from("/fake/steady"),
            status_code: Some(0),
            stderr: String::new(),
        })
    });

    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
        .with_socket_path(socket.clone())
        .with_reconnect_backoff(Backoff {
            initial: initial_wait,
            max: initial_wait * 2,
        })
        .with_launcher(launcher);

    let connections = Connections::connect_local(config).expect("initial connect");
    let env_id: Ulid = ENVIRONMENT_ID.parse().unwrap();
    assert_eq!(
        next_event(&connections).event,
        ClientEvent::Connected {
            environment_id: env_id,
        }
    );

    // The client waits `initial_wait` before the first attempt and twice that before the
    // second. Waits never end early, so the second comes no sooner than this.
    let second_attempt = Instant::now() + initial_wait * 3;
    drop(first_steady);
    assert_eq!(next_event(&connections).event, ClientEvent::Disconnected);
    thread::sleep(initial_wait * 3 / 2);
    let second_steady = FakeSteady::listen(socket, matching_build());
    if Instant::now() >= second_attempt {
        return false;
    }

    assert_eq!(
        next_event(&connections).event,
        ClientEvent::Connected {
            environment_id: env_id,
        }
    );
    assert_eq!(
        launcher_calls.load(Ordering::SeqCst),
        0,
        "must not auto-start after a single failed attempt"
    );

    drop(connections);
    drop(second_steady);
    true
}

#[test]
fn no_auto_start_never_starts_steady_initially_or_after_disconnect() {
    let scratch = Scratch::new("no-autostart");
    let socket = scratch.socket();
    let calls = Arc::new(AtomicUsize::new(0));

    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
        .with_socket_path(socket.clone())
        .with_auto_start(AutoStartPolicy::NoAutoStart)
        .with_launcher(CallbackLauncher::new(Arc::clone(&calls), |_| {
            panic!("no-auto-start must never invoke launcher")
        }));

    let error = match Connections::connect_local(config) {
        Ok(_) => panic!("expected unreachable error"),
        Err(error) => error,
    };
    assert_eq!(error.exit_status(), ExitStatus::SteadyUnreachable);
    assert!(matches!(error, ConnectError::Unreachable { .. }), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Also verify no-auto-start does not invoke launcher when a live Steady dies.
    let steady = FakeSteady::listen(socket.clone(), matching_build());
    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
        .with_socket_path(socket)
        .with_auto_start(AutoStartPolicy::NoAutoStart)
        .with_reconnect_backoff(Backoff {
            initial: Duration::from_millis(15),
            max: Duration::from_millis(25),
        })
        .with_launcher(CallbackLauncher::new(Arc::clone(&calls), |_| {
            panic!("no-auto-start must never invoke launcher on reconnect")
        }));

    let connections = Connections::connect_local(config).expect("connect to live steady");
    let _ = connections
        .wait_connected(&EnvironmentName::Local, Duration::from_secs(5))
        .unwrap();
    drop(steady);
    assert_eq!(next_event(&connections).event, ClientEvent::Disconnected);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn build_mismatch_rejections_return_exit_3_with_required_messages() {
    // 1. Steady runs a newer version -> upgrade stead message, exit 3.
    let scratch = Scratch::new("mismatch-upgrade");
    let steady = FakeSteady::listen(
        scratch.socket(),
        test_build("0.2.0", "2222222222222222222222222222222222222222"),
    );
    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(
            test_build("0.1.0", "1111111111111111111111111111111111111111"),
            ClientKind::Stead,
        ))
        .with_socket_path(scratch.socket());
    let connections = Connections::connect_local(config).unwrap();
    let error = connections
        .wait_connected(&EnvironmentName::Local, Duration::from_secs(5))
        .unwrap_err();
    assert_eq!(error.exit_status(), ExitStatus::VersionMismatch);
    assert_eq!(
        error.to_string(),
        "upgrade stead: Steady runs 0.2.0 (22222222), this stead is 0.1.0 (11111111)"
    );
    drop(connections);
    drop(steady);

    // 2. Same version, different git_sha -> points to `stead steady restart`, exit 3.
    let scratch = Scratch::new("mismatch-same-ver");
    let steady = FakeSteady::listen(
        scratch.socket(),
        test_build("0.1.0", "3333333333333333333333333333333333333333"),
    );
    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(
            test_build("0.1.0", "1111111111111111111111111111111111111111"),
            ClientKind::Stead,
        ))
        .with_socket_path(scratch.socket());
    let connections = Connections::connect_local(config).unwrap();
    let error = connections
        .wait_connected(&EnvironmentName::Local, Duration::from_secs(5))
        .unwrap_err();
    assert_eq!(error.exit_status(), ExitStatus::VersionMismatch);
    let message = error.to_string();
    assert!(message.contains("stead steady restart"), "{message}");
    assert!(message.contains("0.1.0 (33333333)"), "{message}");
    assert!(message.contains("0.1.0 (11111111)"), "{message}");
    drop(connections);
    drop(steady);
}

/// A connection to a fake Steady that reconnects fast, and a launcher that counts how often it
/// is asked to start Steady, which `start` then does or fails to do.
struct Stoppable {
    scratch: Scratch,
    starts: Arc<AtomicUsize>,
    started: Arc<Mutex<Option<FakeSteady>>>,
    /// Whether starting Steady fails from here on.
    start_fails: Arc<AtomicBool>,
    connections: Connections,
}

impl Stoppable {
    fn connect(name: &str) -> (Self, FakeSteady) {
        let scratch = Scratch::new(name);
        let socket = scratch.socket();
        let first = FakeSteady::listen(socket.clone(), matching_build());
        let starts = Arc::new(AtomicUsize::new(0));
        let started: Arc<Mutex<Option<FakeSteady>>> = Arc::default();
        let start_fails = Arc::new(AtomicBool::new(false));
        let launcher = {
            let started = Arc::clone(&started);
            let start_fails = Arc::clone(&start_fails);
            CallbackLauncher::new(Arc::clone(&starts), move |_| {
                let fails = start_fails.load(Ordering::SeqCst);
                if !fails {
                    *started.lock().unwrap() =
                        Some(FakeSteady::listen(socket.clone(), matching_build()));
                }
                Ok(StartOutput {
                    path: PathBuf::from("/fake/steady"),
                    status_code: Some(i32::from(fails)),
                    stderr: if fails { "no disk space\n" } else { "" }.to_owned(),
                })
            })
        };
        let config = LocalConnectConfig::from_env()
            .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
            .with_socket_path(scratch.socket())
            .with_reconnect_backoff(Backoff {
                initial: Duration::from_millis(5),
                max: Duration::from_millis(20),
            })
            .with_launcher(launcher);
        let connections = Connections::connect_local(config).expect("initial connect");
        let stoppable = Self {
            scratch,
            starts,
            started,
            start_fails,
            connections,
        };
        stoppable.expect_connected();
        (stoppable, first)
    }

    fn starts(&self) -> usize {
        self.starts.load(Ordering::SeqCst)
    }

    #[track_caller]
    fn expect_connected(&self) {
        let event = next_event(&self.connections).event;
        assert!(matches!(event, ClientEvent::Connected { .. }), "{event:?}");
    }

    #[track_caller]
    fn expect_stopped_on_request(&self) {
        assert_eq!(
            next_event(&self.connections).event,
            ClientEvent::Closed {
                reason: CloseReason::StoppedOnRequest,
            }
        );
        assert_eq!(
            next_event(&self.connections).event,
            ClientEvent::Disconnected
        );
    }

    /// Long enough for dozens of reconnect attempts.
    fn let_reconnects_fail(&self) {
        thread::sleep(Duration::from_millis(300));
    }
}

#[test]
fn a_requested_stop_is_not_auto_started_but_a_later_crash_is() {
    let (stoppable, first) = Stoppable::connect("stop-requested");

    first.stop_on_request();
    stoppable.expect_stopped_on_request();
    stoppable.let_reconnects_fail();
    assert_eq!(stoppable.starts(), 0);

    // It comes back by other means, and then crashes.
    let second = FakeSteady::listen(stoppable.scratch.socket(), matching_build());
    stoppable.expect_connected();
    assert_eq!(stoppable.starts(), 0);
    drop(second);
    assert_eq!(
        next_event(&stoppable.connections).event,
        ClientEvent::Disconnected
    );
    stoppable.expect_connected();
    assert_eq!(stoppable.starts(), 1);

    drop(stoppable.connections);
    drop(stoppable.started.lock().unwrap().take());
}

#[test]
fn a_stopped_steady_is_started_when_the_user_asks() {
    let (stoppable, first) = Stoppable::connect("stop-start");
    first.stop_on_request();
    stoppable.expect_stopped_on_request();

    stoppable.start_fails.store(true, Ordering::SeqCst);
    stoppable.connections.start_steady();
    let failure = wait_for(|| stoppable.connections.take_start_failure()).expect("a failure");
    assert!(failure.contains("no disk space"), "{failure}");
    stoppable.let_reconnects_fail();
    assert_eq!(stoppable.starts(), 1, "it stays stopped");

    stoppable.start_fails.store(false, Ordering::SeqCst);
    stoppable.connections.start_steady();
    stoppable.expect_connected();
    assert_eq!(stoppable.starts(), 2);
    assert_eq!(stoppable.connections.take_start_failure(), None);

    drop(stoppable.connections);
    drop(stoppable.started.lock().unwrap().take());
}

/// The socket of a Steady that is still shutting down: it takes a connection, and only then says
/// that it stopped on request and is gone.
struct Stopping {
    listener: UnixListener,
    socket: PathBuf,
}

impl Stopping {
    fn listen(socket: PathBuf) -> Self {
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let _ = fs::remove_file(&socket);
        Self {
            listener: UnixListener::bind(&socket).unwrap(),
            socket,
        }
    }

    fn accept(&self) -> UnixStream {
        self.listener.accept().unwrap().0
    }

    fn finish(self, mut connection: UnixStream) {
        drop(self.listener);
        fs::remove_file(&self.socket).unwrap();
        connection.write_all(&stopped_on_request()).unwrap();
    }
}

#[test]
fn a_new_command_starts_a_steady_that_it_found_on_its_way_out() {
    let scratch = Scratch::new("stop-new-command");
    let socket = scratch.socket();
    let stopping = Stopping::listen(socket.clone());
    let starts = Arc::new(AtomicUsize::new(0));
    let started: Arc<Mutex<Option<FakeSteady>>> = Arc::default();
    let launcher = {
        let (socket, started) = (socket.clone(), Arc::clone(&started));
        CallbackLauncher::new(Arc::clone(&starts), move |_| {
            *started.lock().unwrap() = Some(FakeSteady::listen(socket.clone(), matching_build()));
            Ok(StartOutput {
                path: PathBuf::from("/fake/steady"),
                status_code: Some(0),
                stderr: String::new(),
            })
        })
    };
    let config = LocalConnectConfig::from_env()
        .with_client_config(ClientConfig::local(matching_build(), ClientKind::Stead))
        .with_socket_path(socket)
        .with_reconnect_backoff(Backoff {
            initial: Duration::from_millis(5),
            max: Duration::from_millis(20),
        })
        .with_launcher(launcher);
    let connections = Connections::connect_local(config).expect("the socket accepts");
    let connection = stopping.accept();
    stopping.finish(connection);

    connections
        .wait_connected(&EnvironmentName::Local, Duration::from_secs(5))
        .expect("a new command starts Steady");
    assert_eq!(starts.load(Ordering::SeqCst), 1);
    drop(connections);
    drop(started.lock().unwrap().take());
}

#[test]
fn asking_to_start_a_steady_that_is_still_shutting_down_starts_it_once_it_is_gone() {
    let (stoppable, first) = Stoppable::connect("stop-early-start");
    first.stop_on_request();
    stoppable.expect_stopped_on_request();

    let stopping = Stopping::listen(stoppable.scratch.socket());
    let connection = stopping.accept();
    stoppable.connections.start_steady();
    stopping.finish(connection);

    assert_eq!(
        next_event(&stoppable.connections).event,
        ClientEvent::Closed {
            reason: CloseReason::StoppedOnRequest,
        }
    );
    stoppable.expect_connected();
    assert_eq!(stoppable.starts(), 1);
    drop(stoppable.connections);
    drop(stoppable.started.lock().unwrap().take());
}
