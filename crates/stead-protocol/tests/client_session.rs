//! The client session core, where the conformance fixtures can't reach: an owner that
//! reconnects before draining every output, a resync in the middle of a Terminal's snapshot,
//! an empty snapshot, and input too long for one frame.

use stead_protocol::client::{ClientConfig, ClientEvent, ClientSession, Output};
use stead_protocol::codec::{Frame, MAX_FRAME_LEN, length_prefixed};
use stead_protocol::handshake::{Build, Capabilities, ClientKind, PROTOCOL_MAJOR, ServerHello};
use stead_protocol::request::{Outcome, RequestBody, Response, ResponseBody};
use stead_protocol::stream::{SubscriptionId, TerminalResync};
use stead_protocol::terminal::{TerminalId, TerminalSize};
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

fn size(columns: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(columns, rows).unwrap()
}

/// An open session that has asked to attach a View to a Terminal, and that attach's answer,
/// which promises a snapshot of `snapshot_len` bytes.
fn attaching(snapshot_len: u64) -> (ClientSession, SubscriptionId, Frame) {
    let mut session = ClientSession::new(ClientConfig::local(build(), ClientKind::Stead));
    session.connected();
    session.handle_frame(server_hello());
    session.handle_frame(Frame::Control(ControlFrame::Welcome {}));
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
