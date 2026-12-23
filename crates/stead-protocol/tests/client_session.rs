//! The client session core, where the conformance fixtures can't reach: an owner that
//! reconnects before draining every output, what the Environment index cache holds between
//! events, a server that repeats itself, a resync in the middle of a Terminal's snapshot, an
//! empty snapshot, and input too long for one frame.

use serde_json::{Value, json};
use stead_protocol::client::{ClientConfig, ClientEvent, ClientSession, Output};
use stead_protocol::codec::{Frame, MAX_FRAME_LEN, length_prefixed};
use stead_protocol::handshake::{Build, Capabilities, ClientKind, PROTOCOL_MAJOR, ServerHello};
use stead_protocol::request::{Outcome, RequestBody, Response, ResponseBody};
use stead_protocol::stream::{SubscriptionId, TerminalResync};
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::ThreadId;
use stead_protocol::{ControlFrame, Nonce};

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
fn a_request_queued_when_the_connection_drops_waits_for_the_next_handshake() {
    let mut session = ClientSession::new(ClientConfig::local(build(), ClientKind::Stead));
    session.connected();
    session.handle_frame(server_hello());
    session.handle_frame(Frame::Control(ControlFrame::Welcome {}));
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

const EPOCH: &str = "01KCRT0000EP0CH00000000001";

/// A session whose handshake is done.
fn open_session() -> ClientSession {
    let mut session = ClientSession::new(ClientConfig::local(build(), ClientKind::Stead));
    connect(&mut session);
    session
}

fn connect(session: &mut ClientSession) {
    session.connected();
    session.handle_frame(server_hello());
    session.handle_frame(Frame::Control(ControlFrame::Welcome {}));
    drain(session);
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
