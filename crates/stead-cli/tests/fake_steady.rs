//! The scripted fake Steady, seen through `stead-client` as `stead` sees it.

mod common;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::thread;

use common::fake_steady::{ENVIRONMENT_ID, FakeSteady, fixture_thread_log};
use common::terminal_pane::{put, record};
use common::{PATIENCE, Scratch};
use serde_json::{Value, json};
use stead_cli::build;
use stead_client::{Client, ClientConfig, ClientEvent};
use stead_protocol::ControlFrame;
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::handshake::{Auth, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::stream::Stream;
use stead_protocol::terminal::{
    TerminalEndReason, TerminalId, TerminalRecord, TerminalSize, TerminalState,
};
use stead_protocol::thread_log::{ItemKind, ThreadId};

fn next_event(client: &Client) -> ClientEvent {
    client
        .events()
        .recv_timeout(PATIENCE)
        .expect("the client emits an event")
}

fn connected() -> ClientEvent {
    ClientEvent::Connected {
        environment_id: ENVIRONMENT_ID.parse().unwrap(),
    }
}

/// The outcome of `body`, sent on a client with nothing else going on.
fn ask(client: &Client, body: RequestBody) -> Outcome {
    let request = client.request(body);
    match next_event(client) {
        ClientEvent::Response {
            request_id,
            outcome,
        } if request_id == request => outcome,
        event => panic!("expected the response, got {event:?}"),
    }
}

#[test]
fn a_seeded_thread_log_arrives_as_a_snapshot_then_live_entries() {
    let steady = FakeSteady::new();
    let (thread_id, mut entries) = fixture_thread_log("resume/no_cursor");
    let live = entries.split_off(3);
    steady.append_thread_log(&thread_id, entries);

    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let subscription_id = client.subscribe_thread_log(thread_id.clone(), None);
    assert_eq!(
        next_event(&client),
        ClientEvent::Subscribed { subscription_id }
    );
    let ClientEvent::ThreadLogSnapshot { cursor, items, .. } = next_event(&client) else {
        panic!("the subscription starts with a snapshot");
    };
    assert_eq!(cursor.seq, 3);
    assert_eq!(items.len(), 3);

    steady.append_thread_log(&thread_id, live);
    let ClientEvent::ThreadLogEntry { cursor, .. } = next_event(&client) else {
        panic!("an appended entry arrives live");
    };
    assert_eq!(cursor.seq, 4);
    let (_, items) = client.thread_log(subscription_id).unwrap();
    assert_eq!(
        items.as_slice()[2].kind,
        ItemKind::AssistantMessage {
            text: "I'll run the tests.".to_owned()
        }
    );
}

#[test]
fn a_dropped_client_reconnects_and_resumes_without_missing_or_repeating_entries() {
    let steady = FakeSteady::new();
    let (thread_id, mut entries) = fixture_thread_log("resume/no_cursor");
    let missed = entries.split_off(3);
    steady.append_thread_log(&thread_id, entries);
    let client = steady.client();
    let subscription_id = client.subscribe_thread_log(thread_id.clone(), None);
    while !matches!(next_event(&client), ClientEvent::ThreadLogSnapshot { .. }) {}

    steady.disconnect_clients();
    steady.append_thread_log(&thread_id, missed);

    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    assert_eq!(next_event(&client), connected());
    assert_eq!(
        next_event(&client),
        ClientEvent::Subscribed { subscription_id }
    );
    let ClientEvent::ThreadLogEntry { cursor, .. } = next_event(&client) else {
        panic!("the subscription resumes with the entry it missed");
    };
    assert_eq!(cursor.seq, 4);
}

#[test]
fn canned_responses_answer_in_order_and_anything_else_is_refused() {
    let steady = FakeSteady::new();
    let first = Outcome::Result(ResponseBody::TestIncremented { count: 7 });
    let second = Outcome::Error(RequestError {
        code: ErrorCode::UnknownThread,
        message: "gone".to_owned(),
        details: None,
    });
    steady.respond(RequestBody::TestIncrement, first.clone());
    steady.respond(RequestBody::TestIncrement, second.clone());

    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    assert_eq!(ask(&client, RequestBody::TestIncrement), first);
    assert_eq!(ask(&client, RequestBody::TestIncrement), second);
    let Outcome::Error(error) = ask(&client, RequestBody::TestIncrement) else {
        panic!("a request with no canned response fails");
    };
    assert_eq!(error.code, ErrorCode::UnknownRequest);
}

#[test]
fn a_response_can_be_made_from_the_seeded_index_records() {
    let steady = FakeSteady::new();
    steady.upsert_index_record("thread", "t1", json!({ "title": "First" }));
    steady.upsert_index_record("thread", "t2", json!({ "title": "Second" }));
    steady.upsert_index_record("thread", "t2", json!({ "title": "Renamed" }));
    steady.upsert_index_record("project", "p1", json!({ "name": "stead" }));
    steady.respond_with(|body, index| {
        let RequestBody::TestIncrement = body else {
            return None;
        };
        assert_eq!(
            index.get("thread", "t2"),
            Some(&json!({ "title": "Renamed" }))
        );
        let count = index.of_kind("thread").count() as u64;
        Some(Outcome::Result(ResponseBody::TestIncremented { count }))
    });

    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let counted = Outcome::Result(ResponseBody::TestIncremented { count: 2 });
    assert_eq!(ask(&client, RequestBody::TestIncrement), counted);
}

#[test]
fn seeded_index_records_arrive_as_a_snapshot_then_live_changes() {
    let steady = FakeSteady::new();
    steady.upsert_index_record("thread", "t1", json!({ "title": "First" }));
    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let subscription_id = client.subscribe_environment_index();
    assert_eq!(
        next_event(&client),
        ClientEvent::Subscribed { subscription_id }
    );
    let ClientEvent::EnvironmentIndexSnapshot { records, .. } = next_event(&client) else {
        panic!("the subscription starts with a snapshot");
    };
    assert_eq!(
        records.get("thread", "t1"),
        Some(&json!({ "title": "First" }))
    );

    steady.upsert_index_record("thread", "t2", json!({ "title": "Second" }));
    assert!(matches!(
        next_event(&client),
        ClientEvent::EnvironmentIndexChange { .. }
    ));
    steady.disconnect_clients();
    steady.delete_index_record("thread", "t1");
    while !matches!(
        next_event(&client),
        ClientEvent::EnvironmentIndexChange { .. }
    ) {}

    let (cursor, records) = client.environment_index(subscription_id).unwrap();
    assert_eq!(cursor.unwrap().seq, 3);
    let threads: Vec<_> = records.of_kind("thread").collect();
    assert_eq!(threads, [("t2", &json!({ "title": "Second" }))]);
}

#[test]
fn a_repeated_mutating_request_gets_its_first_response_again() {
    let steady = FakeSteady::new();
    let first = Outcome::Result(ResponseBody::TestIncremented { count: 1 });
    steady.respond(RequestBody::TestIncrement, first.clone());
    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let id = "0191e4a0-0000-7000-8000-000000000001".parse().unwrap();
    for _ in 0..2 {
        client.request_with_client_request_id(RequestBody::TestIncrement, Some(id));
        let ClientEvent::Response { outcome, .. } = next_event(&client) else {
            panic!("the request is answered");
        };
        assert_eq!(outcome, first);
    }
}

/// What a fake Steady that would accept any restart answers to one of `trm_01`, when its index
/// holds `record`.
fn restart(record: Option<TerminalRecord>) -> Outcome {
    let steady = FakeSteady::new();
    if let Some(record) = record {
        put(&steady, &record);
    }
    steady.respond_with(|_, _| Some(Outcome::Result(ResponseBody::TerminalRestarted)));
    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let terminal_id = TerminalId::new("trm_01");
    ask(&client, RequestBody::TerminalRestart { terminal_id })
}

fn assert_refused(record: Option<TerminalRecord>, code: ErrorCode) {
    match restart(record) {
        Outcome::Error(error) => assert_eq!(error.code, code),
        outcome => panic!("expected {code:?}, got {outcome:?}"),
    }
}

/// A non-ephemeral, attachable Terminal whose program has ended.
fn an_ended_record() -> TerminalRecord {
    let reason = TerminalEndReason::Exited { code: 0 };
    TerminalRecord {
        state: TerminalState::Ended { reason },
        ..record("trm_01")
    }
}

#[test]
fn a_restart_of_a_terminal_that_is_unknown_or_ephemeral_is_refused() {
    assert_refused(None, ErrorCode::UnknownTerminal);
    // Even one that would be refused for another reason too.
    let ephemeral = TerminalRecord {
        ephemeral: true,
        attachable: false,
        ..an_ended_record()
    };
    assert_refused(Some(ephemeral), ErrorCode::UnknownTerminal);
}

#[test]
fn a_restart_of_a_terminal_that_is_not_attachable_is_refused() {
    let incompatible = TerminalRecord {
        attachable: false,
        ..record("trm_01")
    };
    assert_refused(Some(incompatible), ErrorCode::TerminalNotAttachable);
}

#[test]
fn a_restart_of_a_running_terminal_is_refused() {
    assert_refused(Some(record("trm_01")), ErrorCode::TerminalRunning);
}

#[test]
fn a_restart_of_an_ended_terminal_gets_the_tests_answer() {
    assert_eq!(
        restart(Some(an_ended_record())),
        Outcome::Result(ResponseBody::TerminalRestarted)
    );
}

#[test]
fn every_request_is_recorded_including_those_the_session_answers() {
    let steady = FakeSteady::new();
    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let thread_id = ThreadId::new("01KCRT0000THREAD0000000009");
    client.request(RequestBody::Ping);
    let subscription_id = client.subscribe_thread_log(thread_id.clone(), None);
    client.request(RequestBody::TestIncrement);

    let increment = steady.wait_for_request(|body| *body == RequestBody::TestIncrement);
    assert!(increment.client_request_id.is_some());
    let bodies: Vec<_> = steady.requests().into_iter().map(|r| r.body).collect();
    assert_eq!(
        bodies,
        [
            RequestBody::Ping,
            RequestBody::Subscribe {
                subscription_id,
                stream: Stream::ThreadLog {
                    thread_id,
                    cursor: None,
                    tail: None,
                },
            },
            RequestBody::TestIncrement,
        ]
    );
}

#[test]
fn a_failed_assertion_in_a_response_fails_the_test() {
    let test = thread::spawn(|| {
        let steady = FakeSteady::new();
        steady.respond_with(|_, _| panic!("the wrong request"));
        let client = steady.client();
        client.request(RequestBody::TestIncrement);
        steady.wait_for_request(|body| *body == RequestBody::TestIncrement);
    });
    let panic = test.join().expect_err("the test fails");
    assert_eq!(panic.downcast_ref(), Some(&"the wrong request"));
}

#[test]
fn it_also_listens_on_a_unix_socket_for_the_real_connect_path() {
    let scratch = Scratch::new("fake-listen");
    let steady = FakeSteady::listen(scratch.socket(), build::current());
    let client = Client::connect_unix(
        ClientConfig::local(build::current(), ClientKind::Stead),
        scratch.socket(),
    );
    assert_eq!(next_event(&client), connected());
    drop(steady);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    assert!(!scratch.socket().exists());
}

fn size(columns: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(columns, rows).unwrap()
}

#[test]
fn a_scripted_terminal_serves_snapshot_live_output_and_resync() {
    let steady = FakeSteady::new();
    let terminal_id = TerminalId::new("trm_01");
    steady.seed_terminal(&terminal_id, size(100, 30), b"initial-screen");

    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let subscription_id = client.attach_terminal(terminal_id.clone(), size(80, 24));
    assert_eq!(
        next_event(&client),
        ClientEvent::TerminalAttached {
            subscription_id,
            size: size(100, 30),
            snapshot: b"initial-screen".to_vec(),
        }
    );

    steady.terminal_output(&terminal_id, b"chunk-1 ");
    steady.terminal_output(&terminal_id, b"chunk-2");
    assert_eq!(
        next_event(&client),
        ClientEvent::TerminalOutput {
            subscription_id,
            bytes: b"chunk-1 ".to_vec(),
        }
    );
    assert_eq!(
        next_event(&client),
        ClientEvent::TerminalOutput {
            subscription_id,
            bytes: b"chunk-2".to_vec(),
        }
    );

    steady.terminal_resync(&terminal_id, size(120, 40), b"resized-screen");
    assert_eq!(
        next_event(&client),
        ClientEvent::TerminalResync {
            subscription_id,
            size: size(120, 40),
            snapshot: b"resized-screen".to_vec(),
        }
    );
}

#[test]
fn two_clients_sharing_a_subscription_id_receive_only_their_own_terminal() {
    let steady = FakeSteady::new();
    let first_terminal = TerminalId::new("trm_01");
    let second_terminal = TerminalId::new("trm_02");
    steady.seed_terminal(&first_terminal, size(80, 24), b"one");
    steady.seed_terminal(&second_terminal, size(90, 30), b"two");

    let first_client = steady.client();
    let second_client = steady.client();
    assert_eq!(next_event(&first_client), connected());
    assert_eq!(next_event(&second_client), connected());

    let first_sub = first_client.attach_terminal(first_terminal.clone(), size(80, 24));
    let second_sub = second_client.attach_terminal(second_terminal.clone(), size(90, 30));
    assert_eq!(first_sub, second_sub);
    assert!(matches!(
        next_event(&first_client),
        ClientEvent::TerminalAttached { .. }
    ));
    assert!(matches!(
        next_event(&second_client),
        ClientEvent::TerminalAttached { .. }
    ));

    steady.terminal_output(&first_terminal, b"-live");
    steady.terminal_resync(&second_terminal, size(100, 20), b"two-resized");
    assert_eq!(
        next_event(&first_client),
        ClientEvent::TerminalOutput {
            subscription_id: first_sub,
            bytes: b"-live".to_vec(),
        }
    );
    assert_eq!(
        next_event(&second_client),
        ClientEvent::TerminalResync {
            subscription_id: second_sub,
            size: size(100, 20),
            snapshot: b"two-resized".to_vec(),
        }
    );

    // Reconnecting replays the initial snapshot plus output delivered before the drop.
    steady.disconnect_clients();
    assert_eq!(next_event(&first_client), ClientEvent::Disconnected);
    assert_eq!(next_event(&first_client), connected());
    assert_eq!(
        next_event(&first_client),
        ClientEvent::TerminalAttached {
            subscription_id: first_sub,
            size: size(80, 24),
            snapshot: b"one-live".to_vec(),
        }
    );
}

#[test]
fn an_ended_terminal_keeps_its_last_screen_stops_output_and_updates_the_index() {
    let steady = FakeSteady::new();
    let terminal_id = TerminalId::new("trm_ended");
    steady.seed_terminal(&terminal_id, size(80, 24), b"final ");
    steady.upsert_index_record(
        "terminal",
        terminal_id.as_str(),
        json!({ "kind": "shell", "title": "zsh" }),
    );
    steady.terminal_output(&terminal_id, b"output");

    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let index_sub = client.subscribe_environment_index();
    while !matches!(
        next_event(&client),
        ClientEvent::EnvironmentIndexSnapshot { .. }
    ) {}

    steady.end_terminal(&terminal_id, TerminalEndReason::Exited { code: 42 });
    assert!(matches!(
        next_event(&client),
        ClientEvent::EnvironmentIndexChange { .. }
    ));
    let (_, records) = client.environment_index(index_sub).unwrap();
    assert_eq!(
        records.get("terminal", terminal_id.as_str()),
        Some(&json!({
            "kind": "shell",
            "title": "zsh",
            "state": { "type": "ended", "reason": { "type": "exited", "code": 42 } },
        }))
    );

    // Late attaches still receive the last screen; live output after end is dropped.
    let sub = client.attach_terminal(terminal_id.clone(), size(80, 24));
    assert_eq!(
        next_event(&client),
        ClientEvent::TerminalAttached {
            subscription_id: sub,
            size: size(80, 24),
            snapshot: b"final output".to_vec(),
        }
    );
    steady.terminal_output(&terminal_id, b"ignored");
    steady.terminal_resync(&terminal_id, size(100, 30), b"final resized");
    assert_eq!(
        next_event(&client),
        ClientEvent::TerminalResync {
            subscription_id: sub,
            size: size(100, 30),
            snapshot: b"final resized".to_vec(),
        }
    );
}

#[test]
fn not_attachable_and_unknown_terminals_refuse_attaches() {
    let steady = FakeSteady::new();
    let incompatible = TerminalId::new("trm_bad");
    let refused = RequestError {
        code: ErrorCode::UnknownTerminal,
        message: "incompatible holder protocol version".to_owned(),
        details: None,
    };
    steady.set_terminal_not_attachable(&incompatible, refused.clone());

    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let bad_sub = client.attach_terminal(incompatible, size(80, 24));
    assert_eq!(
        next_event(&client),
        ClientEvent::SubscribeFailed {
            subscription_id: bad_sub,
            error: refused,
        }
    );

    let unknown_sub = client.attach_terminal(TerminalId::new("trm_missing"), size(80, 24));
    let ClientEvent::SubscribeFailed {
        subscription_id,
        error,
    } = next_event(&client)
    else {
        panic!("an unknown terminal refuses the attach");
    };
    assert_eq!(subscription_id, unknown_sub);
    assert_eq!(error.code, ErrorCode::UnknownTerminal);
}

#[test]
fn terminal_binary_input_and_resize_requests_are_recorded() {
    let steady = FakeSteady::new();
    let terminal_id = TerminalId::new("trm_io");
    steady.seed_terminal(&terminal_id, size(80, 24), b"$ ");

    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let subscription_id = client.attach_terminal(terminal_id.clone(), size(80, 24));
    assert!(matches!(
        next_event(&client),
        ClientEvent::TerminalAttached { .. }
    ));

    client.terminal_input(subscription_id, b"ls\r");
    client.terminal_input(subscription_id, b"\x1b[A");
    client.resize_terminal(subscription_id, size(132, 43));

    let first_input = steady.wait_for_terminal_input(|input| input.bytes == b"ls\r");
    let second_input = steady.wait_for_terminal_input(|input| input.bytes == b"\x1b[A");
    let resize = steady.wait_for_terminal_resize(|resize| resize.size == size(132, 43));

    assert_eq!(first_input.terminal_id, terminal_id);
    assert_eq!(second_input.terminal_id, terminal_id);
    assert_eq!(first_input.view, second_input.view);
    assert_eq!(resize.terminal_id, terminal_id);
    assert_eq!(resize.view, first_input.view);
    assert_eq!(steady.terminal_inputs(), [first_input, second_input]);
    assert_eq!(steady.terminal_resizes(), [resize]);
    assert!(steady.requests().iter().any(|request| {
        request.body
            == RequestBody::TerminalResize {
                subscription_id,
                size: size(132, 43),
            }
    }));
}

fn send_raw_json(stream: &mut UnixStream, value: &Value) {
    let payload = serde_json::to_vec(value).unwrap();
    let len = u32::try_from(1 + payload.len()).unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(&[0]).unwrap();
    stream.write_all(&payload).unwrap();
}

fn next_frame(stream: &mut UnixStream, decoder: &mut length_prefixed::Decoder) -> Frame {
    let mut buf = [0; 4096];
    loop {
        if let Some(frame) = decoder.next_frame().unwrap() {
            return frame;
        }
        let read = stream.read(&mut buf).unwrap();
        assert!(read > 0, "unexpected EOF waiting for frame");
        decoder.push(&buf[..read]);
    }
}

#[test]
fn terminal_and_layout_requests_are_recorded_with_their_full_json_payloads() {
    let scratch = Scratch::new("fake-raw-requests");
    let steady = FakeSteady::listen(scratch.socket(), build::current());
    let mut stream = UnixStream::connect(scratch.socket()).unwrap();
    let mut decoder = length_prefixed::Decoder::new();

    // Handshake.
    assert!(matches!(
        next_frame(&mut stream, &mut decoder),
        Frame::Control(ControlFrame::ServerHello(_))
    ));
    let hello = Frame::Control(ControlFrame::Hello(Hello {
        protocol_major: PROTOCOL_MAJOR,
        build: build::current(),
        capabilities: Capabilities::new(),
        client_kind: ClientKind::Stead,
        auth: Auth::Local,
    }));
    stream
        .write_all(&length_prefixed::encode(&hello).unwrap())
        .unwrap();
    assert!(matches!(
        next_frame(&mut stream, &mut decoder),
        Frame::Control(ControlFrame::Welcome { device_id: None })
    ));

    let expected_bodies = vec![
        json!({
            "type": "terminal_palette",
            "palette": {
                "foreground": { "r": 255, "g": 255, "b": 255 },
                "background": { "r": 40, "g": 44, "b": 52 },
                "scheme": "dark",
            },
        }),
        json!({
            "type": "terminal_open",
            "thread_id": "t1",
            "command": "htop",
            "on_exit": "keep",
            "ephemeral": false,
            "placement": { "type": "new_tab", "position": { "type": "end" } },
        }),
        json!({
            "type": "terminal_close",
            "terminal_id": "trm_01",
        }),
        json!({
            "type": "terminal_restart",
            "terminal_id": "trm_01",
        }),
        json!({
            "type": "open_items_layout_edit",
            "project_id": "p1",
            "thread_id": "t1",
            "base_revision": 3,
            "layout": { "version": 1, "revision": 3, "conversation_pane": null, "tabs": [] },
        }),
    ];
    for (index, body) in expected_bodies.iter().enumerate() {
        let id = (index + 1) as u64;
        send_raw_json(
            &mut stream,
            &json!({
                "type": "request",
                "id": id,
                "client_request_id": format!("0191e4a0-0000-7000-8000-00000000000{id}"),
                "body": body,
            }),
        );
        // The fake Steady keeps the connection open even for request types this build doesn't know.
        let Frame::Control(ControlFrame::Response(response)) =
            next_frame(&mut stream, &mut decoder)
        else {
            panic!("expected a response frame");
        };
        assert_eq!(response.id, id);
    }

    let last = steady.wait_for_raw_request(|body| body["type"] == "open_items_layout_edit");
    assert_eq!(last["id"], 5);
    let recorded_bodies: Vec<Value> = steady
        .raw_requests()
        .into_iter()
        .map(|request| request["body"].clone())
        .collect();
    assert_eq!(recorded_bodies, expected_bodies);

    // Every one of these five requests now decodes as a typed `RequestBody` variant rather than
    // `RequestBody::Unsupported`.
    let typed = steady.requests();
    assert_eq!(typed.len(), 5);
    assert!(matches!(typed[0].body, RequestBody::TerminalPalette { .. }));
    assert!(matches!(typed[1].body, RequestBody::TerminalOpen(_)));
    assert!(matches!(typed[2].body, RequestBody::TerminalClose { .. }));
    assert!(matches!(typed[3].body, RequestBody::TerminalRestart { .. }));
    assert!(matches!(
        typed[4].body,
        RequestBody::OpenItemsLayoutEdit { .. }
    ));
}
