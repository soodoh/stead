//! The server session's Terminal streams, where the conformance fixtures can't reach: what
//! Steady core passes on for a View that has detached, and output too long for one frame.

use std::cell::RefCell;
use std::rc::Rc;

use stead_protocol::codec::{Frame, MAX_FRAME_LEN, length_prefixed};
use stead_protocol::handshake::{Auth, Build, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR};
use stead_protocol::request::{Outcome, Request, RequestBody, RequestError};
use stead_protocol::server::{
    BuildMismatchDecision, BuildMismatchPolicy, DEFAULT_SNAPSHOT_CHUNK_BYTES, DedupeKey,
    DedupeStore, EnvironmentIndexHead, EnvironmentIndexSnapshot, EnvironmentIndexSource, Listener,
    Output, Principal, RecordedIndexChange, RecordedResponse, RequestHandler, ServerConfig,
    ServerSession, TerminalSnapshot, TerminalSource, TerminalViewId, ThreadLogHead,
    ThreadLogSnapshot, ThreadLogSource,
};
use stead_protocol::stream::{Cursor, Stream};
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::{Entry, Items, ThreadId};
use stead_protocol::{ControlFrame, Nonce, Timestamp};

/// Steady core with one blank Terminal, which records the attaches and detaches it is told of.
#[derive(Clone, Default)]
struct Steady {
    attached: Rc<RefCell<Vec<TerminalViewId>>>,
    detached: Rc<RefCell<Vec<TerminalViewId>>>,
}

impl TerminalSource for Steady {
    fn attach_terminal(
        &mut self,
        view: TerminalViewId,
        _: &TerminalId,
        size: TerminalSize,
    ) -> Result<TerminalSnapshot, RequestError> {
        self.attached.borrow_mut().push(view);
        Ok(blank(size))
    }

    fn resize_terminal_view(&mut self, _: TerminalViewId, _: &TerminalId, _: TerminalSize) {}

    fn terminal_input(&mut self, _: TerminalViewId, _: &TerminalId, _: Vec<u8>) {}

    fn detach_terminal(&mut self, view: TerminalViewId, _: &TerminalId) {
        self.detached.borrow_mut().push(view);
    }
}

impl BuildMismatchPolicy for Steady {
    fn local_build_mismatch(&mut self, _: &Build) -> BuildMismatchDecision {
        BuildMismatchDecision::Refuse
    }
}

impl DedupeStore for Steady {
    fn recorded_response(&mut self, _: &DedupeKey) -> Option<RecordedResponse> {
        None
    }
}

impl RequestHandler for Steady {
    fn handle_request(
        &mut self,
        _: Principal,
        body: RequestBody,
        _: Option<DedupeKey>,
        _: Timestamp,
    ) -> Outcome {
        panic!("the session answers every request here itself, not {body:?}");
    }
}

impl ThreadLogSource for Steady {
    fn thread_log_head(&mut self, _: &ThreadId) -> Option<ThreadLogHead> {
        None
    }

    fn thread_log_entries_after(
        &mut self,
        _: &ThreadId,
        _: &Cursor,
        _: usize,
    ) -> Option<Vec<Entry>> {
        None
    }

    fn thread_log_snapshot(&mut self, _: &ThreadId) -> Option<ThreadLogSnapshot> {
        None
    }

    fn thread_log_items_at(&mut self, _: &ThreadId, _: &Cursor) -> Option<Items> {
        None
    }
}

impl EnvironmentIndexSource for Steady {
    fn environment_index_head(&mut self) -> Option<EnvironmentIndexHead> {
        None
    }

    fn environment_index_changes_after(
        &mut self,
        _: &Cursor,
        _: usize,
    ) -> Option<Vec<RecordedIndexChange>> {
        None
    }

    fn environment_index_snapshot(&mut self) -> Option<EnvironmentIndexSnapshot> {
        None
    }
}

fn blank(size: TerminalSize) -> TerminalSnapshot {
    TerminalSnapshot {
        size,
        bytes: Vec::new(),
    }
}

fn send(session: &mut ServerSession<Steady>, frame: ControlFrame) {
    let now = Timestamp::from_unix_millis(0).unwrap();
    session.handle_frame(Frame::Control(frame), now);
}

fn request(session: &mut ServerSession<Steady>, id: u64, body: RequestBody) {
    send(
        session,
        ControlFrame::Request(Request {
            id,
            client_request_id: None,
            body,
        }),
    );
}

const SIZE: (u16, u16) = (80, 24);

/// Attaches a View to the Terminal under subscription id 1.
fn attach(session: &mut ServerSession<Steady>, id: u64) {
    let body = RequestBody::Subscribe {
        subscription_id: 1,
        stream: Stream::Terminal {
            terminal_id: TerminalId::new("01KCRT0000TERM000000000001"),
            size: TerminalSize::new(SIZE.0, SIZE.1).unwrap(),
        },
    };
    request(session, id, body);
}

fn drain(session: &mut ServerSession<Steady>) -> Vec<Output> {
    std::iter::from_fn(|| session.poll_output()).collect()
}

fn open_session(steady: Steady) -> ServerSession<Steady> {
    let build = Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    };
    let config = ServerConfig {
        environment_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        build: build.clone(),
        capabilities: Capabilities::new(),
        listener: Listener::Local,
        snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
    };
    let mut session = ServerSession::new(config, Nonce::from_bytes([0; Nonce::LEN]), steady);
    let hello = Hello {
        protocol_major: PROTOCOL_MAJOR,
        build,
        capabilities: Capabilities::new(),
        client_kind: ClientKind::Stead,
        auth: Auth::Local,
    };
    send(&mut session, ControlFrame::Hello(hello));
    assert!(session.is_open());
    session
}

/// Steady core can have output or a resync on its way to a View that the client detaches
/// meanwhile. The View attached next under the same id has a snapshot that holds them already.
#[test]
fn what_was_meant_for_a_detached_view_never_reaches_the_one_that_reuses_its_id() {
    let steady = Steady::default();
    let mut session = open_session(steady.clone());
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
    let mut session = open_session(steady.clone());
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
