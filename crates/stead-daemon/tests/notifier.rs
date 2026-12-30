//! Integration tests for the macOS notification sink (`MacosSink`), the local `notifier.sock`
//! IPC protocol, Aqua session diagnostics for `doctor`, and click routing across Steady restarts
//! and the 10-minute no-client click buffer.

mod common;

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use common::claude::{FakeClaude, Follower};
use common::{Home, build, outcome, wait_for};
use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection};
use stead_daemon::notifications::macos::{
    APP_BUNDLE_NAME, BACKEND_NAME, MacosSink, MacosSinkConfig,
};
use stead_daemon::notifications::sink::{BackendState, BackendStatus, MakeSinks};
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_fake_harness::{Action, Scenario, TurnSpec};
use stead_protocol::Timestamp;
use stead_protocol::handshake::ClientKind;
use stead_protocol::notification::{CLICKS_CAPABILITY, NotificationClicked, NotificationObject};
use stead_protocol::notifier::{
    DaemonMessage, NotifierMessage, NotifierStatus, PROTOCOL_VERSION, notification_id,
    read_message, write_message,
};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody, ViewedObject};
use stead_protocol::thread_log::ThreadId;

/// Long enough for an unwanted notification or click to show up if buggy.
const A_WHILE: Duration = Duration::from_millis(200);

fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => result,
        refused => panic!("refused: {refused:?}"),
    }
}

fn titled(home: &Home, title: &str) -> Follower {
    let thread = Follower::of_a_new_thread(home);
    let rename = RequestBody::ThreadRename {
        thread_id: thread.thread_id.clone(),
        title: Some(title.to_owned()),
    };
    assert_eq!(result(&thread.client, rename), ResponseBody::ThreadRenamed);
    thread
}

fn view(client: &Client, thread_id: &ThreadId, focused: bool, last_input: Timestamp) {
    let body = RequestBody::ViewActivity {
        object: ViewedObject::Thread {
            thread_id: thread_id.clone(),
        },
        focused,
        last_input,
    };
    assert_eq!(result(client, body), ResponseBody::ViewActivityNoted);
}

fn click_client(home: &Home, takes_clicks: bool) -> Client {
    let mut config = ClientConfig::local(build(), ClientKind::Stead);
    if takes_clicks {
        config.capabilities.insert(CLICKS_CAPABILITY.to_owned());
    }
    let socket = home.paths().socket();
    let client = Client::with_dialer(config, Backoff::default(), move || {
        Connection::unix(UnixStream::connect(&socket)?)
    });
    let connected = common::next_event(&client);
    assert!(matches!(connected, ClientEvent::Connected { .. }));
    client
}

#[track_caller]
fn next_click(client: &Client) -> NotificationClicked {
    wait_for("a notification click", || {
        match client.events().try_recv() {
            Ok(ClientEvent::NotificationClicked { click }) => Some(click),
            _ => None,
        }
    })
}

fn wait_for_backend_state(
    steady: &RunningSteady,
    predicate: impl Fn(&BackendState) -> bool,
) -> BackendStatus {
    wait_for("matching notification backend status", || {
        let backends = steady.notification_backends();
        let status = backends
            .into_iter()
            .find(|status| status.backend == BACKEND_NAME)?;
        predicate(&status.state).then_some(status)
    })
}

/// Captures each launch request made by [`MacosSink`].
#[derive(Clone, Default)]
struct LaunchRecorder {
    launches: Arc<Mutex<Vec<(PathBuf, PathBuf)>>>,
    count: Arc<AtomicUsize>,
}

impl LaunchRecorder {
    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    fn wait_for_launch(&self, expected_count: usize) -> (PathBuf, PathBuf) {
        wait_for("Stead Notifier.app launch", || {
            let guard = self.launches.lock().unwrap();
            (guard.len() >= expected_count).then(|| guard[expected_count - 1].clone())
        })
    }

    fn make_sink(&self, aqua: Result<(), String>, app_path: Result<PathBuf, String>) -> MakeSinks {
        let recorder = self.clone();
        Arc::new(move |context| {
            let recorder = recorder.clone();
            let aqua = aqua.clone();
            let app_path = app_path.clone();
            vec![Box::new(MacosSink::start_with(
                MacosSinkConfig {
                    socket_path: context.paths.notifier_socket(),
                    app_path,
                    check_aqua: Box::new(move || aqua.clone()),
                    launch: Box::new(move |app: &Path, socket: &Path| {
                        recorder
                            .launches
                            .lock()
                            .unwrap()
                            .push((app.to_path_buf(), socket.to_path_buf()));
                        recorder.count.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    }),
                    connect_timeout: Duration::from_secs(5),
                },
                context.on_click,
            ))]
        })
    }
}

/// Connects a fake `Stead Notifier.app` peer to `socket_path` and completes the `Hello`/`Welcome`
/// handshake.
fn connect_fake_notifier(socket_path: &Path, status: NotifierStatus) -> UnixStream {
    let mut stream = wait_for("notifier.sock to accept", || {
        UnixStream::connect(socket_path).ok()
    });
    write_message(
        &mut stream,
        &NotifierMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            server: "Stead Notifier 0.0.0".to_owned(),
            status,
        },
    )
    .unwrap();
    let welcome: DaemonMessage = read_message(&mut stream).unwrap().unwrap();
    assert_eq!(
        welcome,
        DaemonMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
        }
    );
    stream
}

fn options_with_sink(home: &Home, sinks: MakeSinks) -> Options {
    Options {
        requests: Arc::new(SteadyRequests),
        notification_sinks: sinks,
        ..home.options()
    }
}

#[test]
fn no_aqua_session_stays_quiet_and_reports_diagnostic_reason() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(TurnSpec::new().with_action(Action::text(["Done without Aqua."])));
    let _claude = FakeClaude::install(&home, &scenario);

    let recorder = LaunchRecorder::default();
    let aqua_reason =
        "no Aqua GUI session is available (Steady is running in a remote session such as SSH)";
    let sinks = recorder.make_sink(
        Err(aqua_reason.to_owned()),
        Ok(PathBuf::from("/opt/stead/libexec/stead").join(APP_BUNDLE_NAME)),
    );
    let steady = home.start(options_with_sink(&home, sinks));

    let status = wait_for_backend_state(&steady, |state| {
        matches!(state, BackendState::Unavailable { .. })
    });
    assert_eq!(
        status,
        BackendStatus {
            backend: BACKEND_NAME,
            state: BackendState::Unavailable {
                reason: aqua_reason.to_owned(),
            },
        }
    );

    let thread = titled(&home, "SSH Thread");
    thread.send("Finish");
    thread.wait_for_turns(1);
    thread::sleep(A_WHILE);

    assert_eq!(
        recorder.count(),
        0,
        "must never launch Stead Notifier.app without an Aqua session"
    );
    assert!(
        !home.paths().notifier_socket().exists(),
        "must not bind notifier.sock without an Aqua session"
    );
}

#[test]
fn missing_notifier_app_stays_quiet_and_reports_diagnostic_reason() {
    let home = Home::new();
    let recorder = LaunchRecorder::default();
    let missing_reason =
        "Stead Notifier.app not found (checked /usr/local/libexec/stead/Stead Notifier.app)";
    let sinks = recorder.make_sink(Ok(()), Err(missing_reason.to_owned()));
    let steady = home.start(options_with_sink(&home, sinks));

    let status = wait_for_backend_state(&steady, |state| {
        matches!(state, BackendState::Unavailable { .. })
    });
    assert_eq!(
        status.state,
        BackendState::Unavailable {
            reason: missing_reason.to_owned(),
        }
    );
    assert_eq!(recorder.count(), 0);
}

#[test]
fn posts_replaces_withdraws_updates_status_and_shuts_down_over_local_socket() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(TurnSpec::new().with_action(Action::text(["First answer."])))
        .with_turn(TurnSpec::new().with_action(Action::text(["Second answer."])));
    let _claude = FakeClaude::install(&home, &scenario);

    let app_bundle = PathBuf::from("/opt/stead/libexec/stead").join(APP_BUNDLE_NAME);
    let recorder = LaunchRecorder::default();
    let sinks = recorder.make_sink(Ok(()), Ok(app_bundle.clone()));
    let steady = home.start(options_with_sink(&home, sinks));

    let (launched_app, launched_socket) = recorder.wait_for_launch(1);
    assert_eq!(launched_app, app_bundle);
    assert_eq!(launched_socket, home.paths().notifier_socket());

    let mut notifier = connect_fake_notifier(&launched_socket, NotifierStatus::Ready);
    let ready =
        wait_for_backend_state(&steady, |state| matches!(state, BackendState::Ready { .. }));
    assert_eq!(
        ready,
        BackendStatus {
            backend: BACKEND_NAME,
            state: BackendState::Ready {
                server: "Stead Notifier 0.0.0".to_owned(),
            },
        }
    );

    // First Turn finishes -> Steady posts a notification over notifier.sock.
    let thread = titled(&home, "Deploy");
    let expected_id = notification_id(&NotificationObject::Thread {
        thread_id: thread.thread_id.clone(),
    });
    thread.send("first");
    let post1: DaemonMessage = read_message(&mut notifier).unwrap().unwrap();
    assert_eq!(
        post1,
        DaemonMessage::Post {
            id: expected_id.clone(),
            title: "Deploy".to_owned(),
            body: "Turn finished\nFirst answer.".to_owned(),
            object: NotificationObject::Thread {
                thread_id: thread.thread_id.clone(),
            },
            needs_you_id: None,
            socket_path: launched_socket.to_string_lossy().into_owned(),
        }
    );

    // Second Turn finishes on the same Thread -> Steady replaces using the exact same id.
    thread.send("second");
    let post2: DaemonMessage = read_message(&mut notifier).unwrap().unwrap();
    assert_eq!(
        post2,
        DaemonMessage::Post {
            id: expected_id.clone(),
            title: "Deploy".to_owned(),
            body: "Turn finished\nSecond answer.".to_owned(),
            object: NotificationObject::Thread {
                thread_id: thread.thread_id.clone(),
            },
            needs_you_id: None,
            socket_path: launched_socket.to_string_lossy().into_owned(),
        }
    );

    // Focusing the Thread withdraws the notification over notifier.sock.
    view(&thread.client, &thread.thread_id, true, home.now());
    let withdraw: DaemonMessage = read_message(&mut notifier).unwrap().unwrap();
    assert_eq!(
        withdraw,
        DaemonMessage::Withdraw {
            id: expected_id.clone(),
        }
    );

    // A permission denial reported by the Notifier updates `doctor`'s backend status.
    write_message(
        &mut notifier,
        &NotifierMessage::Status {
            status: NotifierStatus::Unavailable {
                reason: "notifications are disabled for Stead Notifier in System Settings"
                    .to_owned(),
            },
        },
    )
    .unwrap();
    let denied = wait_for_backend_state(&steady, |state| {
        matches!(state, BackendState::Unavailable { .. })
    });
    assert_eq!(
        denied.state,
        BackendState::Unavailable {
            reason: "notifications are disabled for Stead Notifier in System Settings".to_owned(),
        }
    );

    // Dropping Steady sends a clean Shutdown frame so Stead Notifier.app exits cleanly.
    drop(thread);
    drop(steady);
    let shutdown: DaemonMessage = read_message(&mut notifier).unwrap().unwrap();
    assert_eq!(shutdown, DaemonMessage::Shutdown);
}

#[test]
fn click_routes_to_active_client_and_buffers_for_ten_minutes_when_none_connected() {
    let home = Home::new();
    let recorder = LaunchRecorder::default();
    let sinks = recorder.make_sink(Ok(()), Ok(PathBuf::from("/app/Stead Notifier.app")));
    let _steady = home.start(options_with_sink(&home, sinks));

    let (_, socket) = recorder.wait_for_launch(1);
    let mut notifier = connect_fake_notifier(&socket, NotifierStatus::Ready);

    // A client without `notification_clicks` (e.g. a one-off CLI command) does not consume clicks.
    let cli_only = click_client(&home, false);
    let buffered_thread = ThreadId::new("buffered-thread");
    view(&cli_only, &buffered_thread, true, home.now());

    // Click with no click-capable client connected -> Steady acks and buffers for 10 minutes.
    write_message(
        &mut notifier,
        &NotifierMessage::Clicked {
            id: notification_id(&NotificationObject::Thread {
                thread_id: buffered_thread.clone(),
            }),
            object: Some(NotificationObject::Thread {
                thread_id: buffered_thread.clone(),
            }),
            needs_you_id: Some("ny-42".to_owned()),
        },
    )
    .unwrap();
    assert_eq!(
        read_message::<_, DaemonMessage>(&mut notifier).unwrap(),
        Some(DaemonMessage::ClickAck {
            id: "thread:buffered-thread".to_owned(),
        })
    );

    // 9m59s later, a click-capable `stead` connects and receives the buffered click.
    home.advance_clock(Duration::from_secs(10 * 60 - 1));
    let first = click_client(&home, true);
    assert_eq!(
        next_click(&first),
        NotificationClicked {
            object: NotificationObject::Thread {
                thread_id: buffered_thread.clone(),
            },
            needs_you_id: Some("ny-42".to_owned()),
            activation_token: None,
        }
    );

    // With two clients connected, clicks go to the one with the latest input.
    let second = click_client(&home, true);
    view(&first, &buffered_thread, false, home.now());
    home.advance_clock(Duration::from_secs(1));
    view(&second, &buffered_thread, false, home.now());

    let routed_thread = ThreadId::new("routed-thread");
    write_message(
        &mut notifier,
        &NotifierMessage::Clicked {
            id: "thread:routed-thread".to_owned(),
            object: Some(NotificationObject::Thread {
                thread_id: routed_thread.clone(),
            }),
            needs_you_id: None,
        },
    )
    .unwrap();
    assert_eq!(
        read_message::<_, DaemonMessage>(&mut notifier).unwrap(),
        Some(DaemonMessage::ClickAck {
            id: "thread:routed-thread".to_owned(),
        })
    );
    assert_eq!(
        next_click(&second),
        NotificationClicked {
            object: NotificationObject::Thread {
                thread_id: routed_thread,
            },
            needs_you_id: None,
            activation_token: None,
        }
    );
}

#[test]
fn buffered_click_expires_after_ten_minutes() {
    let home = Home::new();
    let recorder = LaunchRecorder::default();
    let sinks = recorder.make_sink(Ok(()), Ok(PathBuf::from("/app/Stead Notifier.app")));
    let _steady = home.start(options_with_sink(&home, sinks));

    let (_, socket) = recorder.wait_for_launch(1);
    let mut notifier = connect_fake_notifier(&socket, NotifierStatus::Ready);

    write_message(
        &mut notifier,
        &NotifierMessage::Clicked {
            id: "thread:expired-thread".to_owned(),
            object: None,
            needs_you_id: None,
        },
    )
    .unwrap();
    assert_eq!(
        read_message::<_, DaemonMessage>(&mut notifier).unwrap(),
        Some(DaemonMessage::ClickAck {
            id: "thread:expired-thread".to_owned(),
        })
    );

    home.advance_clock(Duration::from_secs(10 * 60));
    let late = click_client(&home, true);
    thread::sleep(A_WHILE);
    while let Ok(event) = late.events().try_recv() {
        assert!(
            !matches!(event, ClientEvent::NotificationClicked { .. }),
            "expired buffered click must not be delivered: {event:?}"
        );
    }
}

#[test]
fn relaunched_notifier_click_survives_steady_restart() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(TurnSpec::new().with_action(Action::text(["Ready before restart."])));
    let _claude = FakeClaude::install(&home, &scenario);

    // Steady #1 posts a notification, and Notifier saves its id and socket_path in userInfo.
    let recorder1 = LaunchRecorder::default();
    let sinks1 = recorder1.make_sink(Ok(()), Ok(PathBuf::from("/app/Stead Notifier.app")));
    let steady1 = home.start(options_with_sink(&home, sinks1));
    let (_, socket1) = recorder1.wait_for_launch(1);
    let mut notifier1 = connect_fake_notifier(&socket1, NotifierStatus::Ready);

    let thread = titled(&home, "Survive Restart");
    let thread_id = thread.thread_id.clone();
    thread.send("work");
    let (saved_id, saved_socket) = match read_message::<_, DaemonMessage>(&mut notifier1)
        .unwrap()
        .unwrap()
    {
        DaemonMessage::Post {
            id, socket_path, ..
        } => (id, PathBuf::from(socket_path)),
        other => panic!("expected Post, got {other:?}"),
    };
    assert_eq!(saved_socket, home.paths().notifier_socket());

    // Stop Steady #1 (and Notifier #1 exits on Shutdown).
    let _ = thread.stop_with(steady1);
    assert_eq!(
        read_message::<_, DaemonMessage>(&mut notifier1).unwrap(),
        Some(DaemonMessage::Shutdown)
    );
    drop(notifier1);

    // Start Steady #2 on the same STEAD_HOME (fresh in-memory notification state).
    let recorder2 = LaunchRecorder::default();
    let sinks2 = recorder2.make_sink(Ok(()), Ok(PathBuf::from("/app/Stead Notifier.app")));
    let _steady2 = home.start(options_with_sink(&home, sinks2));
    let _ = recorder2.wait_for_launch(1);

    // macOS relaunches Stead Notifier.app on click: it connects to `saved_socket` and sends
    // `clicked <id>` even with no `stead` client connected yet.
    let mut relaunched = connect_fake_notifier(&saved_socket, NotifierStatus::Ready);
    write_message(
        &mut relaunched,
        &NotifierMessage::Clicked {
            id: saved_id.clone(),
            object: None,
            needs_you_id: None,
        },
    )
    .unwrap();
    assert_eq!(
        read_message::<_, DaemonMessage>(&mut relaunched).unwrap(),
        Some(DaemonMessage::ClickAck { id: saved_id })
    );

    // The next `stead` client to connect receives the buffered click from before the restart.
    let client = click_client(&home, true);
    assert_eq!(
        next_click(&client),
        NotificationClicked {
            object: NotificationObject::Thread { thread_id },
            needs_you_id: None,
            activation_token: None,
        }
    );
}

#[test]
fn relaunches_notifier_and_flushes_queued_notification_after_disconnect() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(TurnSpec::new().with_action(Action::text(["After disconnect."])));
    let _claude = FakeClaude::install(&home, &scenario);

    let recorder = LaunchRecorder::default();
    let sinks = recorder.make_sink(Ok(()), Ok(PathBuf::from("/app/Stead Notifier.app")));
    let steady = home.start(options_with_sink(&home, sinks));

    let (_, socket) = recorder.wait_for_launch(1);
    let notifier1 = connect_fake_notifier(&socket, NotifierStatus::Ready);
    let _ = wait_for_backend_state(&steady, |state| matches!(state, BackendState::Ready { .. }));

    // Notifier exits unexpectedly -> doctor sees Unavailable.
    drop(notifier1);
    let disconnected = wait_for_backend_state(&steady, |state| {
        matches!(state, BackendState::Unavailable { .. })
    });
    assert!(matches!(
        disconnected.state,
        BackendState::Unavailable { reason } if reason.contains("disconnected")
    ));

    // A new Turn finishes -> Steady relaunches Stead Notifier.app and queues the notification until
    // the relaunched helper completes `Hello`.
    let thread = titled(&home, "Reconnect");
    thread.send("hello");
    let (_, socket2) = recorder.wait_for_launch(2);
    let mut notifier2 = connect_fake_notifier(&socket2, NotifierStatus::Ready);

    let post: DaemonMessage = read_message(&mut notifier2).unwrap().unwrap();
    assert!(matches!(
        post,
        DaemonMessage::Post { title, body, .. }
            if title == "Reconnect" && body == "Turn finished\nAfter disconnect."
    ));
}

#[test]
fn withdraw_while_disconnected_still_withdraws_prior_live_notification_after_reconnect() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(TurnSpec::new().with_action(Action::text(["First live notification."])))
        .with_turn(TurnSpec::new().with_action(Action::text(["Queued replacement."])));
    let _claude = FakeClaude::install(&home, &scenario);

    let recorder = LaunchRecorder::default();
    let sinks = recorder.make_sink(Ok(()), Ok(PathBuf::from("/app/Stead Notifier.app")));
    let steady = home.start(options_with_sink(&home, sinks));

    let (_, socket) = recorder.wait_for_launch(1);
    let mut notifier1 = connect_fake_notifier(&socket, NotifierStatus::Ready);

    // Post first live notification while connected.
    let thread = titled(&home, "Withdraw Race");
    let expected_id = notification_id(&NotificationObject::Thread {
        thread_id: thread.thread_id.clone(),
    });
    thread.send("one");
    let post1: DaemonMessage = read_message(&mut notifier1).unwrap().unwrap();
    assert!(matches!(post1, DaemonMessage::Post { ref id, .. } if *id == expected_id));

    // Notifier disconnects, a second Turn queues a replacement Post, then the user focuses the
    // Thread before the relaunched Notifier connects.
    drop(notifier1);
    let _ = wait_for_backend_state(&steady, |state| {
        matches!(state, BackendState::Unavailable { .. })
    });
    thread.send("two");
    let (_, socket2) = recorder.wait_for_launch(2);
    view(&thread.client, &thread.thread_id, true, home.now());

    // Wait briefly so Steady processes ViewActivity before Notifier #2 connects, then verify
    // Withdraw (not a stale Post or silence) reaches Notifier #2.
    let mut notifier2 = connect_fake_notifier(&socket2, NotifierStatus::Ready);
    let mut saw_withdraw = false;
    for _ in 0..2 {
        match read_message::<_, DaemonMessage>(&mut notifier2).unwrap() {
            Some(DaemonMessage::Withdraw { id, .. }) if id == expected_id => {
                saw_withdraw = true;
                break;
            }
            Some(DaemonMessage::Post { id, .. }) if id == expected_id => {
                // If ViewActivity arrived right after Hello flushed Post, Withdraw follows next.
            }
            other => panic!("unexpected message after reconnect: {other:?}"),
        }
    }
    assert!(saw_withdraw, "prior live notification must be withdrawn");
}

#[test]
fn one_shot_click_immediately_on_connect_is_acknowledged_and_routed() {
    let home = Home::new();
    let recorder = LaunchRecorder::default();
    let sinks = recorder.make_sink(Ok(()), Ok(PathBuf::from("/app/Stead Notifier.app")));
    let _steady = home.start(options_with_sink(&home, sinks));

    let (_, socket) = recorder.wait_for_launch(1);
    let mut stream = wait_for("notifier.sock", || UnixStream::connect(&socket).ok());
    // Send Clicked immediately without Hello to verify no race with writer registration.
    write_message(
        &mut stream,
        &NotifierMessage::Clicked {
            id: "thread:one-shot".to_owned(),
            object: None,
            needs_you_id: None,
        },
    )
    .unwrap();
    assert_eq!(
        read_message::<_, DaemonMessage>(&mut stream).unwrap(),
        Some(DaemonMessage::ClickAck {
            id: "thread:one-shot".to_owned(),
        })
    );

    let client = click_client(&home, true);
    assert_eq!(
        next_click(&client),
        NotificationClicked {
            object: NotificationObject::Thread {
                thread_id: ThreadId::new("one-shot"),
            },
            needs_you_id: None,
            activation_token: None,
        }
    );
}
