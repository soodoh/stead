//! The server session's Terminal streams, where the conformance fixtures can't reach: what
//! Steady core passes on for a View that has detached or started over, and output too long for
//! one frame.

mod common;

use common::{Steady, attach, blank, drain, open_session, request};
use stead_protocol::ControlFrame;
use stead_protocol::codec::{Frame, MAX_FRAME_LEN, length_prefixed};
use stead_protocol::request::RequestBody;
use stead_protocol::server::{DEFAULT_OUTBOUND_QUEUE_BYTES, Output, TerminalSnapshot};
use stead_protocol::stream::TerminalResync;
use stead_protocol::terminal::TerminalSize;

/// Steady core can have output or a resync on its way to a View that the client detaches
/// meanwhile. The View attached next under the same id has a snapshot that holds them already.
#[test]
fn what_was_meant_for_a_detached_view_never_reaches_the_one_that_reuses_its_id() {
    let steady = Steady::default();
    let mut session = open_session(steady.clone(), DEFAULT_OUTBOUND_QUEUE_BYTES);
    attach(&mut session, 1);
    request(
        &mut session,
        2,
        RequestBody::Unsubscribe { subscription_id: 1 },
    );
    attach(&mut session, 3);
    drain(&mut session);
    let (first, second) = match steady.attached.borrow().as_slice() {
        &[first, second] => (first, second),
        views => panic!("expected two attaches, not {views:?}"),
    };
    assert_eq!(*steady.detached.borrow(), [first]);

    session.terminal_output(first, b"stale");
    session.terminal_resync(first, &blank(TerminalSize::new(120, 40).unwrap()));
    assert_eq!(drain(&mut session), []);

    session.terminal_output(second, b"live");
    assert_eq!(
        drain(&mut session),
        [Output::Send(Frame::Stream {
            stream_id: 1,
            bytes: b"live".to_vec(),
        })]
    );
}

#[test]
fn output_too_long_for_one_frame_is_split_into_frames_that_fit() {
    let steady = Steady::default();
    let mut session = open_session(steady.clone(), DEFAULT_OUTBOUND_QUEUE_BYTES);
    attach(&mut session, 1);
    drain(&mut session);
    let view = steady.attached.borrow()[0];

    let output: Vec<u8> = (0..MAX_FRAME_LEN + 10).map(|i| (i % 251) as u8).collect();
    session.terminal_output(view, &output);
    let mut sent = Vec::new();
    for output in drain(&mut session) {
        let Output::Send(frame) = output else {
            panic!("the session closed the connection");
        };
        length_prefixed::encode(&frame).expect("every frame fits");
        let Frame::Stream { bytes, .. } = frame else {
            panic!("expected only stream frames");
        };
        sent.extend(bytes);
    }
    assert!(sent == output, "the frames hold the output, in order");
}

/// Steady core can still have output on its way to a View when the session asks for the snapshot
/// that replaces what the View lost. The snapshot holds that output already.
#[test]
fn what_was_on_its_way_to_a_view_that_fell_behind_never_follows_its_new_snapshot() {
    let steady = Steady::default();
    let mut session = open_session(steady.clone(), 1000);
    attach(&mut session, 1);
    drain(&mut session);
    let view = steady.attached.borrow()[0];
    let snapshot = TerminalSnapshot {
        size: TerminalSize::new(80, 24).unwrap(),
        bytes: b"screen".to_vec(),
    };
    *steady.resync.borrow_mut() = Some(snapshot.clone());

    session.terminal_output(view, &[b'a'; 600]);
    session.terminal_output(view, &[b'b'; 600]);
    assert_eq!(
        drain(&mut session),
        [
            Output::Send(Frame::Control(ControlFrame::TerminalResync(
                TerminalResync {
                    subscription_id: 1,
                    size: snapshot.size,
                    snapshot_len: 6,
                }
            ))),
            Output::Send(Frame::Stream {
                stream_id: 1,
                bytes: snapshot.bytes,
            }),
        ]
    );
    let (old, renewed) = steady.resynced.borrow()[0];
    assert_eq!(old, view);

    session.terminal_output(old, b"stale");
    session.terminal_resync(old, &blank(TerminalSize::new(120, 40).unwrap()));
    assert_eq!(drain(&mut session), []);

    session.terminal_output(renewed, b"live");
    assert_eq!(
        drain(&mut session),
        [Output::Send(Frame::Stream {
            stream_id: 1,
            bytes: b"live".to_vec(),
        })]
    );
}

#[test]
fn a_view_that_fell_behind_ends_when_its_terminal_is_gone() {
    let steady = Steady::default();
    let mut session = open_session(steady.clone(), 1000);
    attach(&mut session, 1);
    drain(&mut session);
    let view = steady.attached.borrow()[0];

    session.terminal_output(view, &[b'a'; 600]);
    session.terminal_output(view, &[b'b'; 600]);
    assert_eq!(drain(&mut session), []);

    let (_, renewed) = steady.resynced.borrow()[0];
    session.terminal_output(renewed, b"more");
    assert_eq!(drain(&mut session), []);
}
