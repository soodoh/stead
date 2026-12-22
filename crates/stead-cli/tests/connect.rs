//! Integration tests for `stead_cli::connect`: auto-start, concurrent "already running"
//! startup, retry failure reporting, reconnect-after-crash restart, no-auto-start policy,
//! and protocol build-mismatch rejections.

mod common;

use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use common::{ENVIRONMENT_ID, MockSteady, Scratch, write_script};
use stead_cli::cli::{AutoStartPolicy, ExitStatus};
use stead_cli::connect::{
    ALREADY_RUNNING_EXIT_CODE, ConnectError, Connections, EnvironmentEvent, EnvironmentName,
    LocalConnectConfig, ProcessSteadyLauncher, StartOutput, StartSpawnError, SteadyLauncher,
};
use stead_client::{Backoff, ClientConfig, ClientEvent};
use stead_protocol::Ulid;
use stead_protocol::handshake::{Build, ClientKind};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};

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
    let server_slot: Arc<Mutex<Option<MockSteady>>> = Arc::new(Mutex::new(None));

    let launcher = {
        let socket = socket.clone();
        let server_slot = Arc::clone(&server_slot);
        CallbackLauncher::new(Arc::clone(&calls), move |_| {
            *server_slot.lock().unwrap() =
                Some(MockSteady::start(socket.clone(), matching_build()));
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
    drop(server_slot.lock().unwrap().take());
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
    let server_slot: Arc<Mutex<Option<MockSteady>>> = Arc::new(Mutex::new(None));
    let launcher = {
        let socket = socket.clone();
        let server_slot = Arc::clone(&server_slot);
        CallbackLauncher::new(Arc::clone(&calls), move |_| {
            *server_slot.lock().unwrap() =
                Some(MockSteady::start(socket.clone(), matching_build()));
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
    drop(server_slot.lock().unwrap().take());
}

#[test]
fn concurrent_already_running_startups_both_succeed_with_backoff() {
    let scratch = Scratch::new("concurrent-start");
    let socket = scratch.socket();
    let server_slot: Arc<Mutex<Option<MockSteady>>> = Arc::new(Mutex::new(None));
    let start_counter = Arc::new(AtomicUsize::new(0));
    let barrier = Arc::new(Barrier::new(2));

    let spawn_client = |already_running_code: i32| {
        let socket = socket.clone();
        let server_slot = Arc::clone(&server_slot);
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
                    let slot_bg = Arc::clone(&server_slot);
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(60));
                        *slot_bg.lock().unwrap() =
                            Some(MockSteady::start(socket_bg, matching_build()));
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
    };

    // Exercise EX_TEMPFAIL (75) as the concurrent "already running" exit code.
    let a = spawn_client(ALREADY_RUNNING_EXIT_CODE);
    let b = spawn_client(ALREADY_RUNNING_EXIT_CODE);
    a.join().unwrap();
    b.join().unwrap();
    drop(server_slot.lock().unwrap().take());

    // Also exercise exit 0 with "steady: already running" stderr.
    let scratch_zero = Scratch::new("concurrent-start-zero");
    let socket_zero = scratch_zero.socket();
    let server_slot_zero: Arc<Mutex<Option<MockSteady>>> = Arc::new(Mutex::new(None));
    let start_counter_zero = Arc::new(AtomicUsize::new(0));
    let barrier_zero = Arc::new(Barrier::new(2));
    let handles: Vec<_> = (0..2)
        .map(|_| {
            let socket = socket_zero.clone();
            let server_slot = Arc::clone(&server_slot_zero);
            let start_counter = Arc::clone(&start_counter_zero);
            let barrier = Arc::clone(&barrier_zero);
            thread::spawn(move || {
                let calls = Arc::new(AtomicUsize::new(0));
                let launcher_socket = socket.clone();
                let launcher = CallbackLauncher::new(calls, move |_| {
                    barrier.wait();
                    let seq = start_counter.fetch_add(1, Ordering::SeqCst);
                    if seq == 0 {
                        let socket_bg = launcher_socket.clone();
                        let slot_bg = Arc::clone(&server_slot);
                        thread::spawn(move || {
                            thread::sleep(Duration::from_millis(40));
                            *slot_bg.lock().unwrap() =
                                Some(MockSteady::start(socket_bg, matching_build()));
                        });
                        Ok(StartOutput {
                            path: PathBuf::from("/fake/steady"),
                            status_code: Some(0),
                            stderr: String::new(),
                        })
                    } else {
                        Ok(StartOutput {
                            path: PathBuf::from("/fake/steady"),
                            status_code: Some(0),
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
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    drop(server_slot_zero.lock().unwrap().take());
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
    let first_server = MockSteady::start(socket.clone(), matching_build());
    let restarted_server: Arc<Mutex<Option<MockSteady>>> = Arc::new(Mutex::new(None));
    let launcher_calls = Arc::new(AtomicUsize::new(0));

    let launcher = {
        let socket = socket.clone();
        let restarted_server = Arc::clone(&restarted_server);
        CallbackLauncher::new(Arc::clone(&launcher_calls), move |_| {
            *restarted_server.lock().unwrap() =
                Some(MockSteady::start(socket.clone(), matching_build()));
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
    first_server.kill(true);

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
    drop(restarted_server.lock().unwrap().take());
}

#[test]
fn reconnect_waits_for_two_failed_attempts_before_auto_starting() {
    let scratch = Scratch::new("reconnect-grace");
    let socket = scratch.socket();
    let first_server = MockSteady::start(socket.clone(), matching_build());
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
            initial: Duration::from_millis(40),
            max: Duration::from_millis(120),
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

    // Drop server #1, let the first reconnect attempt fail (at ~40ms), then bring
    // server #2 up manually before the second attempt (at ~40ms + 80ms = 120ms).
    first_server.kill(true);
    assert_eq!(next_event(&connections).event, ClientEvent::Disconnected);
    thread::sleep(Duration::from_millis(65));
    assert_eq!(
        launcher_calls.load(Ordering::SeqCst),
        0,
        "must not auto-start after a single failed attempt"
    );
    let second_server = MockSteady::start(socket, matching_build());
    assert_eq!(
        next_event(&connections).event,
        ClientEvent::Connected {
            environment_id: env_id,
        }
    );
    assert_eq!(
        launcher_calls.load(Ordering::SeqCst),
        0,
        "manual restart before second failure must not trigger auto-start"
    );

    drop(connections);
    drop(second_server);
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
    let server = MockSteady::start(socket.clone(), matching_build());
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
    server.kill(true);
    assert_eq!(next_event(&connections).event, ClientEvent::Disconnected);
    thread::sleep(Duration::from_millis(120));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn build_mismatch_rejections_return_exit_3_with_required_messages() {
    // 1. Steady runs a newer version -> upgrade stead message, exit 3.
    let scratch = Scratch::new("mismatch-upgrade");
    let server = MockSteady::start(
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
    drop(server);

    // 2. Same version, different git_sha -> points to `stead steady restart`, exit 3.
    let scratch = Scratch::new("mismatch-same-ver");
    let server = MockSteady::start(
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
    drop(server);
}
