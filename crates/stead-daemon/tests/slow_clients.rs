//! Clients that read slowly, or not at all, against a real Steady over its Unix socket. Each
//! test plays that client by hand, since `stead-client` always reads.

mod common;

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use common::{Home, PATIENCE, build, create_thread, next_event, say, thread_id};
use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection, Keepalive};
use stead_daemon::database::WriteTx;
use stead_daemon::database::thread_log::{self, NewEntry};
use stead_daemon::profile::Profiles;
use stead_daemon::serve::Options;
use stead_daemon::session::Requests;
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::handshake::{Auth, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR};
use stead_protocol::request::{Outcome, Request, RequestBody, Response, ResponseBody};
use stead_protocol::server::{DEFAULT_OUTBOUND_QUEUE_BYTES, Principal};
use stead_protocol::stream::Stream;
use stead_protocol::thread_log::{EntryBody, Item, ItemId, ItemKind, Origin};
use stead_protocol::{ControlFrame, Timestamp};

/// For the clients that are only slow, which a busy machine must not turn into dead ones.
const NEVER: Duration = Duration::from_secs(3600);

/// Sets `stream`'s read timeout, ignoring macOS's `EINVAL` once the peer has closed the
/// socket (even with unread bytes still buffered). Zero-duration timeouts and other I/O
/// errors still fail.
fn set_read_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_read_timeout(timeout) {
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        result => result,
    }
}

/// A connection past the handshake, on which the client does only what the test says.
struct ByHand {
    stream: UnixStream,
    decoder: length_prefixed::Decoder,
}

impl ByHand {
    fn connect(home: &Home) -> Self {
        let stream = UnixStream::connect(home.paths().socket()).unwrap();
        set_read_timeout(&stream, Some(PATIENCE)).unwrap();
        let mut client = Self {
            stream,
            decoder: length_prefixed::Decoder::new(),
        };
        client.send(ControlFrame::Hello(Hello {
            protocol_major: PROTOCOL_MAJOR,
            build: build(),
            capabilities: Capabilities::new(),
            client_kind: ClientKind::Stead,
            auth: Auth::Local,
        }));
        assert!(matches!(
            client.receive(),
            Some(ControlFrame::ServerHello(_))
        ));
        assert!(matches!(
            client.receive(),
            Some(ControlFrame::Welcome { .. })
        ));
        client
    }

    fn send(&mut self, frame: ControlFrame) {
        self.stream.write_all(&encode(frame)).unwrap();
    }

    /// Steady's next frame, or `None` once it has closed the connection.
    fn receive(&mut self) -> Option<ControlFrame> {
        let mut buf = vec![0; 64 * 1024];
        loop {
            match self.decoder.next_frame().unwrap() {
                Some(Frame::Control(frame)) => return Some(frame),
                Some(frame) => panic!("not a control frame: {frame:?}"),
                None => {}
            }
            match self.stream.read(&mut buf) {
                Ok(0) => return None,
                Ok(read) => self.decoder.push(&buf[..read]),
                Err(error) if error.kind() == ErrorKind::ConnectionReset => return None,
                Err(error) => panic!("{error}"),
            }
        }
    }
}

fn encode(frame: ControlFrame) -> Vec<u8> {
    length_prefixed::encode(&Frame::Control(frame)).unwrap()
}

fn request(id: u64, body: RequestBody) -> ControlFrame {
    ControlFrame::Request(Request {
        id,
        client_request_id: None,
        body,
    })
}

/// How long each message that [`SayAtLength`] adds is.
const MESSAGE_LEN: usize = 1024 * 1024;

/// Answers `test_increment` by adding a long message to the Thread, which it creates first.
struct SayAtLength;

impl Requests for SayAtLength {
    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        _: Principal,
        _: RequestBody,
        _: &Profiles,
        _: Option<&str>,
        timestamp: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let last_seq = thread_log::last_seq(tx, &thread_id())?;
        if last_seq.is_none() {
            create_thread(tx)?;
        }
        let item = Item {
            id: ItemId::new(format!("item-{}", last_seq.unwrap_or(0) + 1)),
            turn_id: None,
            scope: None,
            session_index: 0,
            anchor: None,
            origin: Origin::Live,
            rewound_by: None,
            resolution: None,
            kind: ItemKind::AssistantMessage {
                text: "x".repeat(MESSAGE_LEN),
            },
        };
        let entry = NewEntry {
            timestamp,
            turn_id: None,
            body: EntryBody::Create { item },
        };
        let count = thread_log::append(tx, &thread_id(), entry)?.seq;
        Ok(Outcome::Result(ResponseBody::TestIncremented { count }))
    }
}

#[test]
fn a_client_that_stops_reading_holds_nobody_up_and_then_gets_every_entry_once() {
    const MESSAGES: u64 = 20;
    let home = Home::new();
    let _steady = home.start(Options {
        requests: Arc::new(SayAtLength),
        dead_after: NEVER,
        ..home.options()
    });
    let (writer, _) = home.connect();
    assert_eq!(say(&writer), 1);

    let mut slow = ByHand::connect(&home);
    slow.send(request(
        1,
        RequestBody::Subscribe {
            subscription_id: 1,
            stream: Stream::ThreadLog {
                thread_id: thread_id(),
                cursor: None,
                tail: Some(1),
            },
        },
    ));
    let answer = slow.receive();
    assert!(
        matches!(answer, Some(ControlFrame::Response(_))),
        "{answer:?}"
    );
    // It reads nothing while the log grows by far more than its queue takes.
    assert!(MESSAGES as usize * MESSAGE_LEN > 4 * DEFAULT_OUTBOUND_QUEUE_BYTES);
    for seq in 2..=MESSAGES {
        assert_eq!(say(&writer), seq);
    }
    slow.send(request(2, RequestBody::Ping));

    let mut next_seq = 2;
    let mut entries_before_the_pong = None;
    while next_seq <= MESSAGES {
        match slow.receive().expect("Steady keeps the connection") {
            ControlFrame::ThreadLogSnapshotChunk(_) | ControlFrame::ThreadLogSnapshotEnd(_) => {}
            ControlFrame::ThreadLogEntry(entry) => {
                assert_eq!(entry.cursor.seq, next_seq);
                next_seq += 1;
            }
            ControlFrame::Response(Response { id: 2, .. }) => {
                entries_before_the_pong = Some(next_seq - 2);
            }
            frame => panic!("unexpected: {frame:?}"),
        }
    }
    // The answer only waits for what was queued before it, which is not the whole log.
    let before =
        entries_before_the_pong.expect("the ping is answered before the client is caught up");
    assert!(before < MESSAGES / 2, "{before}");
}

/// The clone goes on without the connection, which mustn't stay open for it.
#[test]
fn a_connection_that_breaks_during_a_project_clone_closes_at_once() {
    let home = Home::new();
    let user = home.paths().config.parent().unwrap().join("user");
    fs::create_dir_all(&user).unwrap();
    // It takes longer than the test waits, and takes what git adds for arguments of `true`.
    fs::write(
        user.join(".gitconfig"),
        "[core]\n\tsshCommand = \"sleep 60; true\"\n[ssh]\n\tvariant = simple\n",
    )
    .unwrap();
    let _steady = home.start(Options {
        dead_after: NEVER,
        ..home.options()
    });
    let mut client = ByHand::connect(&home);
    client.send(ControlFrame::Request(Request {
        id: 1,
        client_request_id: Some("017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap()),
        body: RequestBody::ProjectClone {
            source: "elsewhere:repo".to_owned(),
            destination: Some(user.join("repo").to_str().unwrap().to_owned()),
            title: None,
        },
    }));
    client.send(request(2, RequestBody::Ping));
    assert!(matches!(
        client.receive(),
        Some(ControlFrame::Response(Response { id: 2, .. }))
    ));

    // Only requests may follow the handshake.
    client.send(ControlFrame::Welcome { device_id: None });
    assert!(matches!(
        client.receive(),
        Some(ControlFrame::ProtocolError { .. })
    ));
    assert_eq!(client.receive(), None);
}

/// Steady stops reading from a client that doesn't read its answers, and goes on once it does.
#[test]
fn a_client_that_reads_no_answers_is_answered_once_it_reads() {
    const REQUESTS: usize = 50_000;
    let home = Home::new();
    let _steady = home.start(Options {
        dead_after: NEVER,
        ..home.options()
    });
    let mut client = ByHand::connect(&home);

    let sent = Arc::new(AtomicUsize::new(0));
    let sender = {
        let (mut stream, sent) = (client.stream.try_clone().unwrap(), Arc::clone(&sent));
        thread::spawn(move || {
            for id in 1..=REQUESTS {
                // Refused, in more bytes than it takes to ask.
                let body = RequestBody::Unsubscribe { subscription_id: 1 };
                stream.write_all(&encode(request(id as u64, body))).unwrap();
                sent.store(id, Ordering::SeqCst);
            }
        })
    };
    let mut before = 0;
    let stuck_at = loop {
        thread::sleep(Duration::from_millis(300));
        let now = sent.load(Ordering::SeqCst);
        if now == before && now > 0 {
            break now;
        }
        before = now;
    };
    assert!(stuck_at < REQUESTS, "Steady took every request");

    for expected in 1..=REQUESTS as u64 {
        let Some(ControlFrame::Response(Response { id, .. })) = client.receive() else {
            panic!("no answer to request {expected}");
        };
        assert_eq!(id, expected);
    }
    sender.join().unwrap();
}

#[test]
fn a_client_that_goes_quiet_is_closed_and_one_that_pings_is_not() {
    let home = Home::new();
    let _steady = home.start(Options {
        dead_after: Duration::from_secs(3),
        ..home.options()
    });
    let socket = home.paths().socket();
    let config = ClientConfig::local(build(), ClientKind::Stead);
    let pinging = Client::with_dialer(config, Backoff::default(), move || {
        let connection = Connection::unix(UnixStream::connect(&socket)?)?;
        Ok(connection.with_keepalive(Keepalive {
            ping_after: Duration::from_millis(100),
            dead_after: PATIENCE,
        }))
    });
    assert!(matches!(
        next_event(&pinging),
        ClientEvent::Connected { .. }
    ));

    // It connects later, so it is quiet for less long than the other has been idle.
    let mut quiet = ByHand::connect(&home);
    assert_eq!(quiet.receive(), None);

    let ping = pinging.request(RequestBody::Ping);
    assert_eq!(
        next_event(&pinging),
        ClientEvent::Response {
            request_id: ping,
            outcome: Outcome::Result(ResponseBody::Pong),
        },
        "its connection never dropped"
    );
}

/// A client can close its sending side and still read what it is owed.
#[test]
fn a_client_that_closes_its_sending_side_still_gets_its_answers() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let mut client = ByHand::connect(&home);
    for id in 1..=100 {
        client.send(request(id, RequestBody::Ping));
    }
    client.stream.shutdown(std::net::Shutdown::Write).unwrap();
    for _ in 1..=100 {
        let answer = client.receive();
        assert!(
            matches!(answer, Some(ControlFrame::Response(_))),
            "{answer:?}"
        );
    }
    assert_eq!(client.receive(), None);
}

#[test]
fn set_read_timeout_rejects_zero_and_drains_a_closed_socket() {
    let (mut stream, mut peer) = UnixStream::pair().unwrap();
    let err = set_read_timeout(&stream, Some(Duration::ZERO)).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert_eq!(err.raw_os_error(), None);

    peer.write_all(b"buffered").unwrap();
    drop(peer);

    set_read_timeout(&stream, Some(PATIENCE)).unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"buffered");
}
