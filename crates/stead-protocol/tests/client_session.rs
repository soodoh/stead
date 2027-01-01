//! The client session core, where the conformance fixtures can't reach: an owner that
//! reconnects before draining every output, a server that can't be reached at all, what the
//! Environment index cache holds between events, a server that repeats itself, a snapshot that
//! overtakes a page of older items, a load that asks for nothing, a resync in the middle of a
//! Terminal's snapshot, an empty snapshot, input too long for one frame, and keepalive pings.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use stead_protocol::client::{ClientAuth, ClientConfig, ClientEvent, ClientSession, Output};
use stead_protocol::codec::{Frame, MAX_FRAME_LEN, length_prefixed};
use stead_protocol::handshake::{
    Auth, Build, Capabilities, ClientKind, DeviceSigner, Ed25519SigningKey, Hello, PROTOCOL_MAJOR,
    PairAuth, RejectReason, ServerHello, device_auth_challenge, pair_auth_challenge,
};
use stead_protocol::pairing::{DeviceName, PairingCode};
use stead_protocol::request::{
    ErrorCode, Outcome, Request, RequestBody, RequestError, Response, ResponseBody,
};
use stead_protocol::settings::SettingsRevision;
use stead_protocol::stream::{
    Cursor, Epoch, SubscriptionId, TerminalResync, ThreadLogSnapshotChunk, ThreadLogSnapshotEnd,
};
use stead_protocol::terminal::{TerminalId, TerminalInputFile, TerminalOpen, TerminalSize};
use stead_protocol::thread_log::{Item, ItemId, ItemKind, Items, Origin, ThreadId, TurnCause};
use stead_protocol::{
    CloseReason, ControlFrame, Ed25519PublicKey, Ed25519Signature, Nonce, Ulid, UuidV7,
};

fn build() -> Build {
    Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    }
}

fn server_hello() -> Frame {
    Frame::Control(ControlFrame::ServerHello(ServerHello {
        protocol_major: PROTOCOL_MAJOR,
        build: build(),
        environment_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        capabilities: Capabilities::new(),
        nonce: Nonce::from_bytes([0; Nonce::LEN]),
    }))
}

fn drain(session: &mut ClientSession) -> Vec<Output> {
    std::iter::from_fn(|| session.poll_output()).collect()
}

#[test]
fn a_file_that_fits_in_no_frame_is_refused_without_sending_it() {
    let mut session = ClientSession::new(ClientConfig::local(build(), ClientKind::Stead));
    session.connected();
    session.handle_frame(server_hello());
    session.handle_frame(Frame::Control(ControlFrame::Welcome { device_id: None }));
    drain(&mut session);
    let body = RequestBody::AttachmentUpload {
        name: "big.bin".to_owned(),
        bytes: vec![0; MAX_FRAME_LEN / 4 * 3],
    };
    let request = session.request(body, None);
    let outputs = drain(&mut session);
    assert!(
        matches!(&outputs[..], [Output::Event(ClientEvent::Response {
            request_id,
            outcome: Outcome::Error(RequestError { code: ErrorCode::AttachmentTooLarge, .. }),
        })] if *request_id == request),
        "{outputs:?}"
    );
}

fn thread_send(text: String) -> RequestBody {
    RequestBody::ThreadSend {
        thread_id: ThreadId::new("01KCRT0000THREAD0000000001"),
        text,
        follow_up: None,
        attachments: Vec::new(),
    }
}

fn frame_len_with_kind_byte(
    id: u64,
    client_request_id: Option<UuidV7>,
    body: RequestBody,
) -> usize {
    let frame = Frame::Control(ControlFrame::Request(Request {
        id,
        client_request_id,
        body,
    }));
    // Subtract the 4-byte u32 length prefix; the 1-byte frame kind stays counted.
    length_prefixed::encode(&frame).unwrap().len() - 4
}

fn assert_request_too_large(outputs: &[Output], expected_id: stead_protocol::client::RequestId) {
    assert!(
        matches!(
            outputs,
            [Output::Event(ClientEvent::Response {
                request_id,
                outcome: Outcome::Error(RequestError {
                    code: ErrorCode::RequestTooLarge,
                    ..
                }),
            })] if *request_id == expected_id
        ),
        "{outputs:?}"
    );
}

fn assert_clean_handshake(outputs: &[Output], context: &str) {
    assert!(
        matches!(
            outputs,
            [
                Output::Send(Frame::Control(ControlFrame::Hello(_))),
                Output::Event(ClientEvent::Connected { .. }),
            ]
        ),
        "{context}: expected only Hello and Connected, got {outputs:?}"
    );
}

#[test]
fn oversized_non_attachment_requests_are_refused_without_tracking_or_sending() {
    let bodies = [
        // Exceeds MAX_FRAME_LEN raw.
        thread_send("a".repeat(MAX_FRAME_LEN)),
        // Under 16 MiB raw, over 16 MiB once JSON-escaped.
        thread_send("\x00".repeat(3 * 1024 * 1024)),
        RequestBody::SettingsReplace {
            base: SettingsRevision::new("rev-1"),
            text: "\n".repeat(9 * 1024 * 1024),
        },
        RequestBody::TerminalOpen(Box::new(TerminalOpen {
            input_file: Some(TerminalInputFile {
                name: "big.bin".to_owned(),
                bytes: vec![0; MAX_FRAME_LEN / 4 * 3],
            }),
            ..TerminalOpen::default()
        })),
    ];

    for (index, body) in bodies.into_iter().enumerate() {
        // Connected: refused immediately, nothing sent now or after reconnect.
        let mut session = open_session();
        let refused = session.request(body.clone(), None);
        assert_request_too_large(&drain(&mut session), refused);
        session.disconnected();
        assert_eq!(
            drain(&mut session),
            [Output::Event(ClientEvent::Disconnected)]
        );
        let outputs = connect(&mut session);
        assert_clean_handshake(&outputs, &format!("body {index} connected reconnect"));

        // Disconnected: refused immediately, nothing sent when connecting.
        let mut session = ClientSession::new(ClientConfig::local(build(), ClientKind::Stead));
        let refused = session.request(body, None);
        assert_request_too_large(&drain(&mut session), refused);
        let outputs = connect(&mut session);
        assert_clean_handshake(&outputs, &format!("body {index} disconnected connect"));
    }

    // Oversized attachment_upload while disconnected still returns attachment_too_large.
    let mut session = ClientSession::new(ClientConfig::local(build(), ClientKind::Stead));
    let refused = session.request(
        RequestBody::AttachmentUpload {
            name: "big.bin".to_owned(),
            bytes: vec![0; MAX_FRAME_LEN / 4 * 3],
        },
        None,
    );
    let outputs = drain(&mut session);
    assert!(
        matches!(
            outputs.as_slice(),
            [Output::Event(ClientEvent::Response {
                request_id,
                outcome: Outcome::Error(RequestError { code: ErrorCode::AttachmentTooLarge, .. }),
            })] if *request_id == refused
        ),
        "{outputs:?}"
    );
    let outputs = connect(&mut session);
    assert_clean_handshake(&outputs, "attachment_upload disconnected connect");
}

#[test]
fn request_frame_limit_counts_envelope_and_kind_byte_exactly() {
    let client_request_id: UuidV7 = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap();
    let base_len = frame_len_with_kind_byte(1, Some(client_request_id), thread_send(String::new()));
    let max_text_len = MAX_FRAME_LEN - base_len;

    // Exact MAX_FRAME_LEN (including kind byte and client_request_id) fits and is sent.
    let mut session = open_session();
    let fitting = session.request(
        thread_send("a".repeat(max_text_len)),
        Some(client_request_id),
    );
    let outputs = drain(&mut session);
    let [Output::Send(frame)] = outputs.as_slice() else {
        panic!("expected one sent frame, got {outputs:?}");
    };
    let encoded = length_prefixed::encode(frame).expect("frame fits length-prefixed limit");
    assert_eq!(encoded.len() - 4, MAX_FRAME_LEN);
    session.handle_frame(Frame::Control(ControlFrame::Response(Response {
        id: 1,
        outcome: Outcome::Result(ResponseBody::ThreadInterruptRequested),
    })));
    assert!(matches!(
        drain(&mut session).as_slice(),
        [Output::Event(ClientEvent::Response { request_id, outcome: Outcome::Result(_) })]
            if *request_id == fitting
    ));

    // One byte longer exceeds length-prefixed framing (even though WebSocket would accept it).
    let mut session = open_session();
    let refused = session.request(
        thread_send("a".repeat(max_text_len + 1)),
        Some(client_request_id),
    );
    assert_request_too_large(&drain(&mut session), refused);

    // Queued while disconnected fitting id=1, then pushed over MAX_FRAME_LEN when 9 subscriptions
    // bump its wire id to 10 (one extra digit).
    let mut session = ClientSession::new(ClientConfig::local(build(), ClientKind::Stead));
    for _ in 0..9 {
        session.subscribe_environment_index();
    }
    let queued = session.request(
        thread_send("a".repeat(max_text_len)),
        Some(client_request_id),
    );
    assert_eq!(drain(&mut session), []);
    session.connected();
    session.handle_frame(server_hello());
    drain(&mut session);
    session.handle_frame(Frame::Control(ControlFrame::Welcome { device_id: None }));
    let outputs = drain(&mut session);
    let sent_requests = outputs
        .iter()
        .filter(|output| matches!(output, Output::Send(_)))
        .count();
    assert_eq!(sent_requests, 9, "only the 9 subscriptions should be sent");
    let refused_events: Vec<_> = outputs
        .iter()
        .filter(|output| {
            matches!(
                output,
                Output::Event(ClientEvent::Response {
                    request_id,
                    outcome: Outcome::Error(RequestError {
                        code: ErrorCode::RequestTooLarge,
                        ..
                    }),
                }) if *request_id == queued
            )
        })
        .collect();
    assert_eq!(refused_events.len(), 1, "{outputs:?}");

    // A borderline AttachmentUpload that fails the loose 1024-byte heuristic yet fits in
    // MAX_FRAME_LEN is still sent; one byte over MAX_FRAME_LEN returns AttachmentTooLarge.
    let base_upload = frame_len_with_kind_byte(
        1,
        None,
        RequestBody::AttachmentUpload {
            name: "a".repeat(200),
            bytes: Vec::new(),
        },
    );
    let raw_bytes_len = (MAX_FRAME_LEN - base_upload) / 4 * 3;
    let exact_name_len = 200
        + (MAX_FRAME_LEN
            - frame_len_with_kind_byte(
                1,
                None,
                RequestBody::AttachmentUpload {
                    name: "a".repeat(200),
                    bytes: vec![0; raw_bytes_len],
                },
            ));
    let mut session = open_session();
    session.request(
        RequestBody::AttachmentUpload {
            name: "a".repeat(exact_name_len),
            bytes: vec![0; raw_bytes_len],
        },
        None,
    );
    let outputs = drain(&mut session);
    assert!(
        matches!(outputs.as_slice(), [Output::Send(_)]),
        "borderline attachment_upload that fits should be sent"
    );

    let mut session = open_session();
    let refused = session.request(
        RequestBody::AttachmentUpload {
            name: "a".repeat(exact_name_len + 1),
            bytes: vec![0; raw_bytes_len],
        },
        None,
    );
    let outputs = drain(&mut session);
    assert!(
        matches!(
            outputs.as_slice(),
            [Output::Event(ClientEvent::Response {
                request_id,
                outcome: Outcome::Error(RequestError {
                    code: ErrorCode::AttachmentTooLarge,
                    ..
                }),
            })] if *request_id == refused
        ),
        "attachment_upload one byte over MAX_FRAME_LEN should return AttachmentTooLarge"
    );
}

#[test]
fn a_request_queued_when_the_connection_drops_waits_for_the_next_handshake() {
    let mut session = ClientSession::new(ClientConfig::local(build(), ClientKind::Stead));
    session.connected();
    session.handle_frame(server_hello());
    session.handle_frame(Frame::Control(ControlFrame::Welcome { device_id: None }));
    drain(&mut session);

    // The request's frame is queued, but the owner reconnects before sending it.
    session.request(RequestBody::Ping, None);
    session.disconnected();
    session.connected();
    let before_the_handshake: Vec<Output> = drain(&mut session)
        .into_iter()
        .filter(|output| !matches!(output, Output::Event(_)))
        .collect();
    assert_eq!(before_the_handshake, []);

    session.handle_frame(server_hello());
    let outputs = drain(&mut session);
    assert!(
        matches!(
            outputs.as_slice(),
            [Output::Send(Frame::Control(ControlFrame::Hello(_)))]
        ),
        "{outputs:?}"
    );
}

/// Such as when the machine a Route leads to has no Steady: a retry would fail the same way.
#[test]
fn a_session_whose_server_cannot_be_reached_says_why_and_stops() {
    let mut session = open_session();
    session.unreachable("no Steady there".to_owned());
    let why = Output::Event(ClientEvent::Unreachable {
        reason: "no Steady there".to_owned(),
    });
    assert_eq!(
        drain(&mut session),
        [Output::Event(ClientEvent::Disconnected), why]
    );
    assert!(session.is_stopped());

    session.unreachable("again".to_owned());
    session.connected();
    session.handle_frame(server_hello());
    assert_eq!(drain(&mut session), []);
}

/// Whether a ping is due is the owner's business, and so is what comes of it: the app sees
/// nothing, and the next connection has its own.
#[test]
fn a_keepalive_ping_is_answered_unseen_and_never_sent_again() {
    let mut session = open_session();
    session.ping();
    let ping = |id| {
        Output::Send(Frame::Control(ControlFrame::Request(Request {
            id,
            client_request_id: None,
            body: RequestBody::Ping,
        })))
    };
    assert_eq!(drain(&mut session), [ping(1)]);
    let pong = json!({ "type": "response", "id": 1, "result": { "type": "pong" } });
    assert_eq!(receive(&mut session, pong), []);

    session.ping();
    assert_eq!(drain(&mut session), [ping(2)]);
    session.disconnected();
    drain(&mut session);
    session.ping();
    session.connected();
    session.handle_frame(server_hello());
    session.handle_frame(Frame::Control(ControlFrame::Welcome { device_id: None }));
    let outputs = drain(&mut session);
    assert!(
        matches!(
            outputs.as_slice(),
            [
                Output::Send(Frame::Control(ControlFrame::Hello(_))),
                Output::Event(ClientEvent::Connected { .. })
            ]
        ),
        "{outputs:?}"
    );
}

const EPOCH: &str = "01KCRT0000EP0CH00000000001";

/// A session whose handshake is done.
fn open_session() -> ClientSession {
    let mut session = ClientSession::new(ClientConfig::local(build(), ClientKind::Stead));
    connect(&mut session);
    session
}

fn connect(session: &mut ClientSession) -> Vec<Output> {
    session.connected();
    session.handle_frame(server_hello());
    session.handle_frame(Frame::Control(ControlFrame::Welcome { device_id: None }));
    drain(session)
}

/// Feeds the session one control frame, and returns the events it emits for it.
fn receive(session: &mut ClientSession, frame: Value) -> Vec<ClientEvent> {
    session.handle_frame(Frame::Control(serde_json::from_value(frame).unwrap()));
    let events = drain(session).into_iter();
    events
        .map(|output| match output {
            Output::Event(event) => event,
            output => panic!("not an event: {output:?}"),
        })
        .collect()
}

fn note(key: &str, value: &str) -> Value {
    json!({ "kind": "test_note", "key": key, "value": value })
}

fn chunk(records: Value) -> Value {
    json!({ "type": "environment_index_snapshot_chunk", "subscription_id": 1, "records": records })
}

fn snapshot_end(seq: u64) -> Value {
    json!({ "type": "environment_index_snapshot_end", "subscription_id": 1,
        "cursor": { "epoch": EPOCH, "seq": seq } })
}

fn change(seq: u64, change: Value) -> Value {
    json!({ "type": "environment_index_change", "subscription_id": 1,
        "cursor": { "epoch": EPOCH, "seq": seq }, "change": change })
}

/// The seq and records of the index cache, as JSON.
fn cache(session: &ClientSession) -> (Option<u64>, Value) {
    let (cursor, records) = session.environment_index(1).unwrap();
    (
        cursor.map(|cursor| cursor.seq),
        serde_json::to_value(records).unwrap(),
    )
}

#[test]
fn the_index_cache_follows_every_snapshot_and_change() {
    let mut session = open_session();
    assert_eq!(session.subscribe_environment_index(), 1);
    drain(&mut session);
    assert_eq!(cache(&session), (None, json!([])));

    // A snapshot replaces the cache only once it is whole.
    receive(&mut session, chunk(json!([note("a", "1")])));
    assert_eq!(cache(&session), (None, json!([])));
    receive(&mut session, chunk(json!([note("b", "1")])));
    receive(&mut session, snapshot_end(2));
    assert_eq!(
        cache(&session),
        (Some(2), json!([note("a", "1"), note("b", "1")]))
    );

    // An upsert replaces the whole value rather than merging into it.
    let titled =
        json!({ "kind": "test_note", "key": "a", "value": { "title": "A", "done": true } });
    let untitled = json!({ "kind": "test_note", "key": "a", "value": { "done": false } });
    receive(
        &mut session,
        change(3, json!({ "type": "upsert", "record": titled })),
    );
    receive(
        &mut session,
        change(4, json!({ "type": "upsert", "record": untitled })),
    );
    receive(
        &mut session,
        change(
            5,
            json!({ "type": "delete", "kind": "test_note", "key": "b" }),
        ),
    );
    assert_eq!(cache(&session), (Some(5), json!([untitled])));

    // The cache outlives the connection, and half a snapshot doesn't.
    receive(&mut session, chunk(json!([note("c", "1")])));
    session.disconnected();
    connect(&mut session);
    assert_eq!(cache(&session), (Some(5), json!([untitled])));
    receive(&mut session, chunk(json!([note("d", "1")])));
    receive(&mut session, snapshot_end(9));
    assert_eq!(cache(&session), (Some(9), json!([note("d", "1")])));
}

#[test]
fn an_index_change_the_cache_already_holds_changes_nothing() {
    let mut session = open_session();
    session.subscribe_environment_index();
    drain(&mut session);
    receive(&mut session, chunk(json!([note("a", "2")])));
    receive(&mut session, snapshot_end(2));

    let repeated = change(1, json!({ "type": "upsert", "record": note("a", "1") }));
    assert_eq!(receive(&mut session, repeated), []);
    assert_eq!(cache(&session), (Some(2), json!([note("a", "2")])));
}

#[test]
fn a_subscription_holds_only_the_stream_it_asked_for() {
    let mut session = open_session();
    let index = session.subscribe_environment_index();
    let log = session.subscribe_thread_log(ThreadId::new("01KCRT0000THREAD0000000001"), None);
    assert_eq!(session.thread_log(index), None);
    assert_eq!(session.environment_index(log), None);

    session.unsubscribe(index);
    assert_eq!(session.environment_index(index), None);
}

fn item(id: &str) -> Item {
    Item {
        id: ItemId::new(id),
        turn_id: None,
        scope: None,
        session_index: 0,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind: ItemKind::TurnStarted {
            cause: TurnCause::Message,
        },
    }
}

fn items(ids: &[&str]) -> Items {
    ids.iter().map(|id| item(id)).collect()
}

/// Delivers a whole snapshot that holds the items with these ids.
fn snapshot(session: &mut ClientSession, subscription_id: SubscriptionId, ids: &[&str]) {
    session.handle_frame(Frame::Control(ControlFrame::ThreadLogSnapshotChunk(
        ThreadLogSnapshotChunk {
            subscription_id,
            items: items(ids).into_iter().collect(),
        },
    )));
    session.handle_frame(Frame::Control(ControlFrame::ThreadLogSnapshotEnd(
        ThreadLogSnapshotEnd {
            subscription_id,
            cursor: Cursor {
                epoch: Epoch(EPOCH.parse().unwrap()),
                seq: 9,
            },
        },
    )));
}

/// Answers the page request with this wire id.
fn answer_page(session: &mut ClientSession, id: u64, ids: &[&str]) {
    session.handle_frame(Frame::Control(ControlFrame::Response(Response {
        id,
        outcome: Outcome::Result(ResponseBody::ThreadLogPage {
            items: items(ids).into_iter().collect(),
            has_older: true,
        }),
    })));
}

/// An open session whose subscription to a tail window holds the items `c` and `d`. Its next
/// request has the wire id 2.
fn holding_a_tail() -> (ClientSession, SubscriptionId) {
    let mut session = open_session();
    let subscription_id =
        session.subscribe_thread_log_tail(ThreadId::new("01KCRT0000THREAD0000000001"), 2);
    snapshot(&mut session, subscription_id, &["c", "d"]);
    drain(&mut session);
    (session, subscription_id)
}

fn held(session: &ClientSession, subscription_id: SubscriptionId) -> Items {
    session.thread_log(subscription_id).unwrap().1.clone()
}

#[test]
fn a_page_overtaken_by_a_snapshot_is_dropped_even_when_another_is_on_its_way() {
    let (mut session, subscription_id) = holding_a_tail();
    session.load_older(subscription_id, 1);
    snapshot(&mut session, subscription_id, &["y", "z"]);
    session.load_older(subscription_id, 1);
    drain(&mut session);

    answer_page(&mut session, 2, &["b"]);
    assert_eq!(drain(&mut session), []);
    assert_eq!(held(&session, subscription_id), items(&["y", "z"]));

    answer_page(&mut session, 3, &["x"]);
    assert_eq!(
        drain(&mut session),
        [Output::Event(ClientEvent::ThreadLogPage {
            subscription_id,
            items: items(&["x"]),
            has_older: true,
        })]
    );
    assert_eq!(held(&session, subscription_id), items(&["x", "y", "z"]));
}

#[test]
fn a_subscription_loads_one_page_at_a_time() {
    let (mut session, subscription_id) = holding_a_tail();
    session.load_older(subscription_id, 1);
    session.load_older(subscription_id, 1);
    let requests = drain(&mut session);
    assert!(
        matches!(
            requests.as_slice(),
            [Output::Send(Frame::Control(ControlFrame::Request(_)))]
        ),
        "{requests:?}"
    );
    answer_page(&mut session, 2, &["b"]);
    drain(&mut session);
    session.load_older(subscription_id, 1);
    answer_page(&mut session, 3, &["a"]);
    assert_eq!(
        held(&session, subscription_id),
        items(&["a", "b", "c", "d"])
    );
}

#[test]
fn a_refused_page_is_reported_and_can_be_asked_for_again() {
    let (mut session, subscription_id) = holding_a_tail();
    session.load_older(subscription_id, 1);
    drain(&mut session);
    let error = RequestError::new(ErrorCode::UnknownItem, "why");
    session.handle_frame(Frame::Control(ControlFrame::Response(Response {
        id: 2,
        outcome: Outcome::Error(error.clone()),
    })));
    assert_eq!(
        drain(&mut session),
        [Output::Event(ClientEvent::ThreadLogPageFailed {
            subscription_id,
            error,
        })]
    );
    session.load_older(subscription_id, 1);
    answer_page(&mut session, 3, &["b"]);
    assert_eq!(held(&session, subscription_id), items(&["b", "c", "d"]));
}

#[test]
fn there_is_nothing_to_load_before_the_first_snapshot() {
    let mut session = ClientSession::new(ClientConfig::local(build(), ClientKind::Stead));
    let subscription_id =
        session.subscribe_thread_log_tail(ThreadId::new("01KCRT0000THREAD0000000001"), 2);
    session.load_older(subscription_id, 1);
    session.connected();
    session.handle_frame(server_hello());
    drain(&mut session);
    session.handle_frame(Frame::Control(ControlFrame::Welcome { device_id: None }));
    let sent = drain(&mut session)
        .into_iter()
        .filter(|output| matches!(output, Output::Send(_)))
        .count();
    assert_eq!(sent, 1, "only the subscribe");
}

fn size(columns: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(columns, rows).unwrap()
}

/// An open session that has asked to attach a View to a Terminal, and that attach's answer,
/// which promises a snapshot of `snapshot_len` bytes.
fn attaching(snapshot_len: u64) -> (ClientSession, SubscriptionId, Frame) {
    let mut session = open_session();
    let terminal_id = TerminalId::new("01KCRT0000TERM000000000001");
    let subscription_id = session.attach_terminal(terminal_id, size(80, 24));
    drain(&mut session);
    let answer = Frame::Control(ControlFrame::Response(Response {
        id: 1,
        outcome: Outcome::Result(ResponseBody::TerminalAttached {
            size: size(80, 24),
            snapshot_len,
        }),
    }));
    (session, subscription_id, answer)
}

#[test]
fn a_resync_replaces_an_attachs_snapshot_that_is_still_arriving() {
    let (mut session, subscription_id, answer) = attaching(8);
    let bytes = |bytes: &[u8]| Frame::Stream {
        stream_id: subscription_id,
        bytes: bytes.to_vec(),
    };
    session.handle_frame(answer);
    session.handle_frame(bytes(b"half"));
    session.handle_frame(Frame::Control(ControlFrame::TerminalResync(
        TerminalResync {
            subscription_id,
            size: size(120, 40),
            snapshot_len: 5,
        },
    )));
    session.handle_frame(bytes(b"fresh"));
    session.handle_frame(bytes(b"live"));
    assert_eq!(
        drain(&mut session),
        [
            Output::Event(ClientEvent::TerminalAttached {
                subscription_id,
                size: size(120, 40),
                snapshot: b"fresh".to_vec(),
            }),
            Output::Event(ClientEvent::TerminalOutput {
                subscription_id,
                bytes: b"live".to_vec(),
            }),
        ]
    );
}

#[test]
fn a_terminal_with_an_empty_snapshot_is_attached_at_once() {
    let (mut session, subscription_id, answer) = attaching(0);
    session.handle_frame(answer);
    assert_eq!(
        drain(&mut session),
        [Output::Event(ClientEvent::TerminalAttached {
            subscription_id,
            size: size(80, 24),
            snapshot: Vec::new(),
        })]
    );
}

#[test]
fn input_too_long_for_one_frame_is_split_into_frames_that_fit() {
    let (mut session, subscription_id, _) = attaching(0);
    let paste: Vec<u8> = (0..MAX_FRAME_LEN + 10).map(|i| (i % 251) as u8).collect();
    session.terminal_input(subscription_id, &paste);
    let mut sent = Vec::new();
    for output in drain(&mut session) {
        let Output::Send(frame) = output else {
            panic!("expected only frames, not {output:?}");
        };
        length_prefixed::encode(&frame).expect("every frame fits");
        let Frame::Stream { stream_id, bytes } = frame else {
            panic!("expected only stream frames");
        };
        assert_eq!(stream_id, subscription_id);
        sent.extend(bytes);
    }
    assert!(sent == paste, "the frames hold the input, in order");
}

#[test]
fn device_auth_signs_each_connections_fresh_nonce_and_binds_the_environment_id() {
    let key = Ed25519SigningKey::from_seed([0x33; Ed25519SigningKey::SEED_LEN]);
    let device_id: Ulid = "01KCRT0000DEVC000000000001".parse().unwrap();
    let env_a: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let env_b: Ulid = "01KCRT0000ENVB000000000002".parse().unwrap();
    let nonce_1 = Nonce::from_bytes([0x10; Nonce::LEN]);
    let nonce_2 = Nonce::from_bytes([0x20; Nonce::LEN]);

    let mut session = ClientSession::new(ClientConfig::device(
        build(),
        ClientKind::Stead,
        device_id,
        key.clone(),
    ));
    session.connected();
    session.handle_frame(Frame::Control(ControlFrame::ServerHello(ServerHello {
        protocol_major: PROTOCOL_MAJOR,
        build: build(),
        environment_id: env_a,
        capabilities: Capabilities::new(),
        nonce: nonce_1,
    })));
    let outputs = drain(&mut session);
    let [Output::Send(Frame::Control(ControlFrame::Hello(hello_1)))] = outputs.as_slice() else {
        panic!("expected a hello frame");
    };
    let Auth::Device {
        device_id: sent_id_1,
        signature: sig_1,
    } = hello_1.auth
    else {
        panic!("expected device auth, got {:?}", hello_1.auth);
    };
    assert_eq!(sent_id_1, device_id);
    assert!(
        key.public_key()
            .verify(&device_auth_challenge(env_a, &nonce_1, device_id), &sig_1)
    );

    // Reconnect with a fresh nonce: the client signs the new nonce, not the old one.
    session.handle_frame(Frame::Control(ControlFrame::Welcome { device_id: None }));
    drain(&mut session);
    session.disconnected();
    drain(&mut session);
    session.connected();
    session.handle_frame(Frame::Control(ControlFrame::ServerHello(ServerHello {
        protocol_major: PROTOCOL_MAJOR,
        build: build(),
        environment_id: env_a,
        capabilities: Capabilities::new(),
        nonce: nonce_2,
    })));
    let outputs = drain(&mut session);
    let [Output::Send(Frame::Control(ControlFrame::Hello(hello_2)))] = outputs.as_slice() else {
        panic!("expected a hello frame");
    };
    let Auth::Device {
        signature: sig_2, ..
    } = hello_2.auth
    else {
        panic!("expected device auth");
    };
    assert_ne!(sig_1, sig_2);
    assert!(
        key.public_key()
            .verify(&device_auth_challenge(env_a, &nonce_2, device_id), &sig_2)
    );
    assert!(
        !key.public_key()
            .verify(&device_auth_challenge(env_a, &nonce_1, device_id), &sig_2)
    );

    // The same key shared with a second Environment signs a distinct challenge bound to env_b.
    let mut session_b = ClientSession::new(ClientConfig::device(
        build(),
        ClientKind::Stead,
        device_id,
        key.clone(),
    ));
    session_b.connected();
    session_b.handle_frame(Frame::Control(ControlFrame::ServerHello(ServerHello {
        protocol_major: PROTOCOL_MAJOR,
        build: build(),
        environment_id: env_b,
        capabilities: Capabilities::new(),
        nonce: nonce_1,
    })));
    let outputs_b = drain(&mut session_b);
    let [
        Output::Send(Frame::Control(ControlFrame::Hello(Hello {
            auth: Auth::Device {
                signature: sig_b, ..
            },
            ..
        }))),
    ] = outputs_b.as_slice()
    else {
        panic!("expected device auth hello");
    };
    assert_ne!(sig_1, *sig_b);
    assert!(
        key.public_key()
            .verify(&device_auth_challenge(env_b, &nonce_1, device_id), sig_b)
    );
    assert!(
        !key.public_key()
            .verify(&device_auth_challenge(env_a, &nonce_1, device_id), sig_b)
    );
}

#[test]
fn device_revoked_stops_the_client_session() {
    let key = Ed25519SigningKey::from_seed([0x44; Ed25519SigningKey::SEED_LEN]);
    let device_id: Ulid = "01KCRT0000DEVC000000000001".parse().unwrap();
    let mut session = ClientSession::new(ClientConfig::device(
        build(),
        ClientKind::Stead,
        device_id,
        key,
    ));
    session.connected();
    session.handle_frame(server_hello());
    drain(&mut session);
    session.handle_frame(Frame::Control(ControlFrame::Rejected {
        reason: RejectReason::DeviceRevoked,
    }));
    assert!(session.is_stopped());
    assert_eq!(
        drain(&mut session),
        [
            Output::Event(ClientEvent::Rejected {
                reason: RejectReason::DeviceRevoked,
            }),
            Output::Close,
        ]
    );
}

/// The auth block of the one `hello` that the session sends in answer to a `server_hello`.
fn auth_after_server_hello(
    session: &mut ClientSession,
    environment_id: Ulid,
    nonce: Nonce,
) -> Auth {
    session.handle_frame(server_hello_for(environment_id, nonce));
    match drain(session).as_slice() {
        [Output::Send(Frame::Control(ControlFrame::Hello(hello)))] => hello.auth.clone(),
        outputs => panic!("expected a hello frame, got {outputs:?}"),
    }
}

#[test]
fn a_client_pairs_once_and_then_connects_as_the_new_device() {
    let key = Ed25519SigningKey::from_seed([0x66; Ed25519SigningKey::SEED_LEN]);
    let environment_id: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let device_id: Ulid = "01KCRT0000DEVC000000000001".parse().unwrap();
    let code: PairingCode = "7K3M9QXZ".parse().unwrap();
    let name: DeviceName = "work-mac".parse().unwrap();
    let config = ClientConfig::pair(
        build(),
        ClientKind::Stead,
        code.clone(),
        name.clone(),
        key.clone(),
    );
    let auth = config.auth.clone();
    // A Route can have the session pair just as its configuration can.
    let local = ClientConfig::local(build(), ClientKind::Stead);
    for (config, route_auth) in [(config, None), (local, Some(auth))] {
        let mut session = ClientSession::new(config);
        let connect = |session: &mut ClientSession| match &route_auth {
            Some(auth) => session.connected_with_auth(auth.clone()),
            None => session.connected(),
        };
        connect(&mut session);
        let nonce = Nonce::from_bytes([0x10; Nonce::LEN]);
        let auth = auth_after_server_hello(&mut session, environment_id, nonce);
        let public_key = key.public_key();
        let challenge = pair_auth_challenge(environment_id, &nonce, &code, &public_key, &name);
        assert_eq!(
            auth,
            Auth::Pair(Box::new(PairAuth {
                code: code.clone(),
                public_key,
                device_name: name.clone(),
                signature: key.sign(&challenge),
            }))
        );

        session.handle_frame(Frame::Control(ControlFrame::Welcome {
            device_id: Some(device_id),
        }));
        assert_eq!(
            drain(&mut session),
            [
                Output::Event(ClientEvent::Paired { device_id }),
                Output::Event(ClientEvent::Connected { environment_id }),
            ]
        );

        // The code is used up, so the next connection proves the key instead.
        session.disconnected();
        drain(&mut session);
        connect(&mut session);
        let nonce = Nonce::from_bytes([0x20; Nonce::LEN]);
        let auth = auth_after_server_hello(&mut session, environment_id, nonce);
        assert_eq!(
            auth,
            Auth::Device {
                device_id,
                signature: key.sign_device_auth(environment_id, &nonce, device_id),
            }
        );
        session.handle_frame(Frame::Control(ControlFrame::Welcome { device_id: None }));
        assert_eq!(
            drain(&mut session),
            [Output::Event(ClientEvent::Connected { environment_id })]
        );
    }
}

#[test]
fn a_refused_pairing_code_stops_the_client_session() {
    let mut session = ClientSession::new(ClientConfig::pair(
        build(),
        ClientKind::Stead,
        "7K3M9QXZ".parse().unwrap(),
        "work-mac".parse().unwrap(),
        Ed25519SigningKey::from_seed([0x66; Ed25519SigningKey::SEED_LEN]),
    ));
    session.connected();
    session.handle_frame(server_hello());
    drain(&mut session);
    session.handle_frame(Frame::Control(ControlFrame::Rejected {
        reason: RejectReason::PairingCodeInvalid,
    }));
    assert!(session.is_stopped());
}

#[derive(Debug)]
struct CountingSigner {
    inner: Ed25519SigningKey,
    signs: Arc<AtomicUsize>,
}

impl DeviceSigner for CountingSigner {
    fn public_key(&self) -> Ed25519PublicKey {
        self.inner.public_key()
    }

    fn sign(&self, message: &[u8]) -> Ed25519Signature {
        self.signs.fetch_add(1, Ordering::Relaxed);
        self.inner.sign(message)
    }
}

fn server_hello_for(environment_id: Ulid, nonce: Nonce) -> Frame {
    Frame::Control(ControlFrame::ServerHello(ServerHello {
        protocol_major: PROTOCOL_MAJOR,
        build: build(),
        environment_id,
        capabilities: Capabilities::new(),
        nonce,
    }))
}

#[test]
fn pinned_environment_id_rejects_a_mismatched_server_before_sending_hello_and_allows_failover() {
    let env_a: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let env_b: Ulid = "01KCRT0000ENVB000000000002".parse().unwrap();
    let device_id: Ulid = "01KCRT0000DEVC000000000001".parse().unwrap();
    let signs = Arc::new(AtomicUsize::new(0));
    let signer = CountingSigner {
        inner: Ed25519SigningKey::from_seed([0x55; Ed25519SigningKey::SEED_LEN]),
        signs: Arc::clone(&signs),
    };

    let config = ClientConfig::device(build(), ClientKind::Stead, device_id, signer)
        .with_pinned_environment_id(env_a);
    let mut session = ClientSession::new(config);
    let queued_ping = session.request(RequestBody::Ping, None);

    // First Route reaches a different Steady: no hello is sent and nothing is signed.
    session.connected();
    session.handle_frame(server_hello_for(
        env_b,
        Nonce::from_bytes([0x11; Nonce::LEN]),
    ));
    assert_eq!(
        drain(&mut session),
        [
            Output::EnvironmentMismatch {
                expected: env_a,
                actual: env_b,
            },
            Output::Close,
        ]
    );
    assert_eq!(signs.load(Ordering::Relaxed), 0);
    assert!(!session.is_open());
    assert!(!session.is_stopped());

    // Any further frame from the rejected server is ignored until a new transport connects.
    session.handle_frame(Frame::Control(ControlFrame::Welcome { device_id: None }));
    assert_eq!(drain(&mut session), []);
    assert!(!session.is_open());

    // Failover to another Route that reaches the pinned Environment succeeds and sends the queued
    // request.
    session.connected();
    session.handle_frame(server_hello_for(
        env_a,
        Nonce::from_bytes([0x22; Nonce::LEN]),
    ));
    let outputs = drain(&mut session);
    assert!(
        matches!(
            outputs.as_slice(),
            [Output::Send(Frame::Control(ControlFrame::Hello(Hello {
                auth: Auth::Device { .. },
                ..
            })))]
        ),
        "{outputs:?}"
    );
    assert_eq!(signs.load(Ordering::Relaxed), 1);

    session.handle_frame(Frame::Control(ControlFrame::Welcome { device_id: None }));
    let outputs = drain(&mut session);
    assert!(
        matches!(
            outputs.as_slice(),
            [
                Output::Event(ClientEvent::Connected { environment_id }),
                Output::Send(Frame::Control(ControlFrame::Request(Request {
                    id: 1,
                    body: RequestBody::Ping,
                    ..
                }))),
            ] if *environment_id == env_a
        ),
        "{outputs:?}"
    );

    session.handle_frame(Frame::Control(ControlFrame::Response(Response {
        id: 1,
        outcome: Outcome::Result(ResponseBody::Pong),
    })));
    assert_eq!(
        drain(&mut session),
        [Output::Event(ClientEvent::Response {
            request_id: queued_ping,
            outcome: Outcome::Result(ResponseBody::Pong),
        })]
    );
}

#[test]
fn close_frame_emits_closed_event_without_stopping_reconnect() {
    let mut session = open_session();
    session.handle_frame(Frame::Control(ControlFrame::Close {
        reason: CloseReason::StoppedOnRequest,
    }));
    assert_eq!(
        drain(&mut session),
        [Output::Event(ClientEvent::Closed {
            reason: CloseReason::StoppedOnRequest,
        })]
    );
    assert!(!session.is_stopped());

    // When the transport drops right after, Disconnected follows and reconnect works.
    session.disconnected();
    assert_eq!(
        drain(&mut session),
        [Output::Event(ClientEvent::Disconnected)]
    );
    connect(&mut session);
    assert!(session.is_open());

    // A Close frame arriving during handshake also surfaces its reason.
    session.disconnected();
    drain(&mut session);
    session.connected();
    session.handle_frame(Frame::Control(ControlFrame::Close {
        reason: CloseReason::StoppedOnRequest,
    }));
    assert_eq!(
        drain(&mut session),
        [Output::Event(ClientEvent::Closed {
            reason: CloseReason::StoppedOnRequest,
        })]
    );
    assert!(!session.is_stopped());
}

#[test]
fn connected_with_auth_overrides_auth_for_one_connection_only() {
    let env_a: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let device_id: Ulid = "01KCRT0000DEVC000000000001".parse().unwrap();
    let key = Arc::new(Ed25519SigningKey::from_seed(
        [0x66; Ed25519SigningKey::SEED_LEN],
    ));

    let mut session = ClientSession::new(
        ClientConfig::local(build(), ClientKind::Stead).with_pinned_environment_id(env_a),
    );

    // Network Route authenticates with Device auth.
    session.connected_with_auth(ClientAuth::Device {
        device_id,
        signer: Arc::clone(&key) as Arc<dyn DeviceSigner>,
    });
    session.handle_frame(server_hello_for(
        env_a,
        Nonce::from_bytes([0x10; Nonce::LEN]),
    ));
    let outputs = drain(&mut session);
    assert!(
        matches!(
            outputs.as_slice(),
            [Output::Send(Frame::Control(ControlFrame::Hello(Hello {
                auth: Auth::Device { device_id: id, .. },
                ..
            })))] if *id == device_id
        ),
        "{outputs:?}"
    );
    session.disconnected();
    drain(&mut session);

    // SSH Route falls back to Local auth when connected with Local or default connected().
    session.connected();
    session.handle_frame(server_hello_for(
        env_a,
        Nonce::from_bytes([0x20; Nonce::LEN]),
    ));
    let outputs = drain(&mut session);
    assert!(
        matches!(
            outputs.as_slice(),
            [Output::Send(Frame::Control(ControlFrame::Hello(Hello {
                auth: Auth::Local,
                ..
            })))]
        ),
        "{outputs:?}"
    );
}

#[test]
fn undrained_environment_mismatch_outputs_are_cleared_on_disconnect_or_reconnect() {
    let env_a: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let env_b: Ulid = "01KCRT0000ENVB000000000002".parse().unwrap();
    let mut session = ClientSession::new(
        ClientConfig::local(build(), ClientKind::Stead).with_pinned_environment_id(env_a),
    );

    // Mismatch queues EnvironmentMismatch + Close, but owner calls disconnected() before draining.
    session.connected();
    session.handle_frame(server_hello_for(env_b, Nonce::from_bytes([1; Nonce::LEN])));
    session.disconnected();
    assert_eq!(drain(&mut session), []);

    // Same when owner calls connected() directly without draining first.
    session.connected();
    session.handle_frame(server_hello_for(env_b, Nonce::from_bytes([2; Nonce::LEN])));
    session.connected();
    assert_eq!(drain(&mut session), []);

    // Next connection to env_a completes cleanly without stale outputs.
    session.handle_frame(server_hello_for(env_a, Nonce::from_bytes([3; Nonce::LEN])));
    let outputs = drain(&mut session);
    assert!(
        matches!(
            outputs.as_slice(),
            [Output::Send(Frame::Control(ControlFrame::Hello(_)))]
        ),
        "{outputs:?}"
    );
}
