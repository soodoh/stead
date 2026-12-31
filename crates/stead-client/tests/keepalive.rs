//! The client over a real socket, whose far end the test plays by hand: it pings when it has
//! nothing else to send, drops a connection that brings nothing, and can be dropped itself while
//! the server takes nothing.

use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection, Keepalive};
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::handshake::{Build, Capabilities, ClientKind, PROTOCOL_MAJOR, ServerHello};
use stead_protocol::request::{Outcome, Request, RequestBody, Response, ResponseBody};
use stead_protocol::{CloseReason, ControlFrame, Nonce, Ulid};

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
        self.send(ControlFrame::Welcome { device_id: None });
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

/// A request with a `cwd` of `len` bytes, to make it as long as a test needs.
fn thread_create(len: usize) -> RequestBody {
    RequestBody::ThreadCreate {
        cwd: "/".repeat(len),
        title: None,
        options: None,
        workspace: None,
    }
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
    let request = client.request(thread_create(LEN));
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
    client.request(thread_create(8 * 1024 * 1024));
    assert_connected(&client);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
}

/// Drops `client`, and says how long that took.
fn time_to_drop(client: Client) -> Duration {
    let (dropped, took) = mpsc::channel();
    // On a thread of its own, so that a drop that hangs fails the test.
    thread::spawn(move || {
        let started = Instant::now();
        drop(client);
        let _ = dropped.send(started.elapsed());
    });
    took.recv_timeout(PATIENCE).expect("the drop returns")
}

/// As when the network goes away, and the user quits before the keepalive notices.
#[test]
fn a_client_is_dropped_promptly_even_while_a_write_blocks() {
    let (client, connections) = client(NEVER, NEVER);
    let mut server = accept(&connections);
    server.shake_hands();
    assert_connected(&client);
    // More than a socket buffers.
    client.request(thread_create(8 * 1024 * 1024));
    // Once some of it is here, the client is writing it, and the rest has nowhere to go.
    server.stream.read_exact(&mut [0]).unwrap();
    time_to_drop(client);
}

#[test]
fn what_is_queued_when_the_client_is_dropped_still_goes_out() {
    let (client, connections) = client(NEVER, NEVER);
    let mut server = accept(&connections);
    server.shake_hands();
    assert_connected(&client);
    // The first is more than a socket buffers, so the second is still queued behind it.
    const LEN: usize = 1024 * 1024;
    client.request(thread_create(LEN));
    client.request(RequestBody::Ping);
    let dropping = thread::spawn(move || time_to_drop(client));
    // The server is busy for a moment, so the drop starts with both still to send.
    thread::sleep(Duration::from_millis(100));
    let first = server.receive();
    assert!(
        matches!(
            &first,
            ControlFrame::Request(Request { body, .. }) if *body == thread_create(LEN)
        ),
        "not the long request"
    );
    assert_eq!(server.receive(), ping(2));
    dropping.join().unwrap();
}

#[test]
fn an_idle_client_is_dropped_without_a_wait() {
    let (client, connections) = client(NEVER, NEVER);
    let mut server = accept(&connections);
    server.shake_hands();
    assert_connected(&client);
    // Less than the grace that a client with something left to send gets.
    let took = time_to_drop(client);
    assert!(took < Duration::from_secs(1), "{took:?}");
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

/// Writes to a socket until `is_broken`, and then fails as a write to a closed one does, after
/// telling `failed`.
struct BreakingWriter {
    stream: UnixStream,
    is_broken: Arc<AtomicBool>,
    failed: mpsc::Sender<()>,
}

impl Write for BreakingWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.is_broken.load(Ordering::SeqCst) {
            let _ = self.failed.send(());
            return Err(ErrorKind::BrokenPipe.into());
        }
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

#[test]
fn why_a_server_closed_is_heard_though_a_write_to_it_failed_first() {
    let (accepted, connections) = mpsc::channel();
    let is_broken = Arc::new(AtomicBool::new(false));
    let (failed, has_failed) = mpsc::channel();
    let breaking = Arc::clone(&is_broken);
    let config = ClientConfig::local(build(), ClientKind::Stead);
    let backoff = Backoff {
        initial: NEVER,
        max: NEVER,
    };
    let client = Client::with_dialer(config, backoff, move || {
        let (ours, theirs) = UnixStream::pair()?;
        accepted
            .send(ServerEnd {
                stream: theirs,
                decoder: length_prefixed::Decoder::new(),
            })
            .map_err(|_| ErrorKind::ConnectionRefused)?;
        let writer = BreakingWriter {
            stream: ours.try_clone()?,
            is_broken: Arc::clone(&breaking),
            failed: failed.clone(),
        };
        Ok(Connection::new(ours, writer, || {}))
    });
    let mut server = accept(&connections);
    server.shake_hands();
    assert_connected(&client);

    is_broken.store(true, Ordering::SeqCst);
    client.request(RequestBody::Ping);
    has_failed
        .recv_timeout(PATIENCE)
        .expect("the client writes");
    server.send(ControlFrame::Close {
        reason: CloseReason::StoppedOnRequest,
    });
    drop(server);

    assert_eq!(
        next_event(&client),
        ClientEvent::Closed {
            reason: CloseReason::StoppedOnRequest,
        }
    );
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
}
