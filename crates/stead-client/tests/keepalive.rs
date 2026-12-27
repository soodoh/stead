//! The client's keepalive over a real socket, whose far end the test plays by hand: the client
//! pings when it has nothing else to send, and drops a connection that brings nothing.

use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection, Keepalive};
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::handshake::{Build, Capabilities, ClientKind, PROTOCOL_MAJOR, ServerHello};
use stead_protocol::request::{Outcome, Request, RequestBody, Response, ResponseBody};
use stead_protocol::{ControlFrame, Nonce, Ulid};

/// How long a test waits for something that must happen.
const PATIENCE: Duration = Duration::from_secs(25);
/// Long enough that nothing in a test comes near it.
const NEVER: Duration = Duration::from_secs(3600);

fn build() -> Build {
    Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    }
}

fn environment_id() -> Ulid {
    "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()
}

/// When the tests that wait for a dead connection give up on it. A busy machine must shake hands
/// sooner than this.
const DEAD_AFTER: Duration = Duration::from_secs(2);

/// Sets `stream`'s read timeout, ignoring macOS's `EINVAL` once the peer has closed the
/// socket (even with unread bytes still buffered). Zero-duration timeouts and other I/O
/// errors still fail.
fn set_read_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_read_timeout(timeout) {
        // `stead-client` has no `libc` dependency; stdlib's zero-duration `InvalidInput` has no
        // raw OS error, whereas macOS's closed-socket `EINVAL` carries one.
        Err(err) if err.kind() == ErrorKind::InvalidInput && err.raw_os_error().is_some() => Ok(()),
        result => result,
    }
}

/// The server's end of a connection.
struct ServerEnd {
    stream: UnixStream,
    decoder: length_prefixed::Decoder,
}

impl ServerEnd {
    fn send(&mut self, frame: ControlFrame) {
        let bytes = length_prefixed::encode(&Frame::Control(frame)).unwrap();
        self.stream.write_all(&bytes).unwrap();
    }

    /// The client's next frame, or `None` if none comes within `wait`.
    fn receive_within(&mut self, wait: Duration) -> Option<ControlFrame> {
        set_read_timeout(&self.stream, Some(wait)).unwrap();
        let mut buf = [0; 4096];
        loop {
            match self.decoder.next_frame().unwrap() {
                Some(Frame::Control(frame)) => return Some(frame),
                Some(frame) => panic!("not a control frame: {frame:?}"),
                None => {}
            }
            match self.stream.read(&mut buf) {
                Ok(0) => panic!("the client closed the connection"),
                Ok(read) => self.decoder.push(&buf[..read]),
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return None;
                }
                Err(error) => panic!("{error}"),
            }
        }
    }

    fn receive(&mut self) -> ControlFrame {
        self.receive_within(PATIENCE)
            .expect("the client sends a frame")
    }

    fn shake_hands(&mut self) {
        self.send(ControlFrame::ServerHello(ServerHello {
            protocol_major: PROTOCOL_MAJOR,
            build: build(),
            environment_id: environment_id(),
            capabilities: Capabilities::new(),
            nonce: Nonce::from_bytes([7; Nonce::LEN]),
        }));
        let hello = self.receive();
        assert!(matches!(hello, ControlFrame::Hello(_)), "{hello:?}");
        self.send(ControlFrame::Welcome {});
    }

    fn pong(&mut self, id: u64) {
        let outcome = Outcome::Result(ResponseBody::Pong);
        self.send(ControlFrame::Response(Response { id, outcome }));
    }
}

/// A client with this keepalive, and the server's end of each connection it opens.
fn client(ping_after: Duration, dead_after: Duration) -> (Client, Receiver<ServerEnd>) {
    let (accepted, connections) = mpsc::channel();
    let backoff = Backoff {
        initial: Duration::from_millis(1),
        max: Duration::from_millis(1),
    };
    let config = ClientConfig::local(build(), ClientKind::Stead);
    let client = Client::with_dialer(config, backoff, move || {
        let (ours, theirs) = UnixStream::pair()?;
        accepted
            .send(ServerEnd {
                stream: theirs,
                decoder: length_prefixed::Decoder::new(),
            })
            .map_err(|_| ErrorKind::ConnectionRefused)?;
        Ok(Connection::unix(ours)?.with_keepalive(Keepalive {
            ping_after,
            dead_after,
        }))
    });
    (client, connections)
}

fn accept(connections: &Receiver<ServerEnd>) -> ServerEnd {
    connections
        .recv_timeout(PATIENCE)
        .expect("the client connects")
}

fn next_event(client: &Client) -> ClientEvent {
    client
        .events()
        .recv_timeout(PATIENCE)
        .expect("the client emits an event")
}

fn assert_connected(client: &Client) {
    let environment_id = environment_id();
    assert_eq!(
        next_event(client),
        ClientEvent::Connected { environment_id }
    );
}

fn ping(id: u64) -> ControlFrame {
    ControlFrame::Request(Request {
        id,
        client_request_id: None,
        body: RequestBody::Ping,
    })
}

#[test]
fn an_idle_client_pings_again_and_again_and_the_app_hears_nothing_of_it() {
    let (client, connections) = client(Duration::from_millis(20), NEVER);
    let mut server = accept(&connections);
    server.shake_hands();
    for id in 1..=5 {
        assert_eq!(server.receive(), ping(id));
        server.pong(id);
    }
    assert_connected(&client);
    assert!(client.events().try_recv().is_err());
}

/// Steady hears nothing from a client that only reads, however busy the connection is.
#[test]
fn a_client_that_is_sent_a_steady_stream_pings_too() {
    let (_client, connections) = client(Duration::from_millis(100), NEVER);
    let mut server = accept(&connections);
    server.shake_hands();
    let quiet = Duration::from_millis(1);
    let pinged = (0..PATIENCE.as_millis()).find_map(|_| {
        // An answer to nothing, which only keeps the client busy.
        server.pong(1000);
        server.receive_within(quiet)
    });
    assert_eq!(pinged, Some(ping(1)));
}

#[test]
fn a_connection_that_brings_nothing_is_dropped_and_replaced() {
    let (client, connections) = client(Duration::from_millis(50), DEAD_AFTER);
    // It opens, and then the server is gone without a word.
    let mut silent = accept(&connections);
    silent.shake_hands();
    assert_connected(&client);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    // This one doesn't even greet the client.
    let _mute = accept(&connections);
    let mut server = accept(&connections);
    server.shake_hands();
    assert_connected(&client);
}

/// The server has nothing to say until it has the whole request, however long that takes.
#[test]
fn a_connection_that_takes_a_long_request_slowly_is_kept() {
    let (client, connections) = client(NEVER, DEAD_AFTER);
    let mut server = accept(&connections);
    server.shake_hands();
    const LEN: usize = 8 * 1024 * 1024;
    let request = client.request(RequestBody::ThreadCreate {
        cwd: "/".repeat(LEN),
        title: None,
        options: None,
        workspace: None,
    });
    let mut buf = vec![0; 64 * 1024];
    let mut taken = 0;
    let started = Instant::now();
    let id = loop {
        if let Some(frame) = server.decoder.next_frame().unwrap() {
            let Frame::Control(ControlFrame::Request(request)) = frame else {
                panic!("not a request: {frame:?}");
            };
            break request.id;
        }
        // At an even pace, whatever the socket's buffers hold.
        let due = DEAD_AFTER.mul_f64(1.5 * taken as f64 / LEN as f64);
        thread::sleep(due.saturating_sub(started.elapsed()));
        let read = server.stream.read(&mut buf).unwrap();
        assert_ne!(read, 0, "the client closed the connection");
        taken += read;
        server.decoder.push(&buf[..read]);
    };
    assert!(started.elapsed() > DEAD_AFTER, "it wasn't slow enough");
    server.pong(id);
    assert_connected(&client);
    assert_eq!(
        next_event(&client),
        ClientEvent::Response {
            request_id: request,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
}

/// The client can be in the middle of sending when the server stops reading.
#[test]
fn a_dead_connection_is_dropped_even_while_a_write_to_it_blocks() {
    let (client, connections) = client(NEVER, DEAD_AFTER);
    let mut silent = accept(&connections);
    silent.shake_hands();
    // More than a socket buffers.
    client.request(RequestBody::ThreadCreate {
        cwd: "/".repeat(8 * 1024 * 1024),
        title: None,
        options: None,
        workspace: None,
    });
    assert_connected(&client);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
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
