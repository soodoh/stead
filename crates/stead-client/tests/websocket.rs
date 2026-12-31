//! The WebSocket transport over real sockets. The test plays Steady by hand behind a real WebSocket
//! server, with TLS where the Route says `wss://`, and runs an HTTP CONNECT proxy of its own.
//!
//! What a `wss://` Route does depends on the environment: the proxy variables, and `SSL_CERT_FILE`,
//! which names the certificates to trust. So the tests that depend on it run the client in a process
//! of its own, which is this test binary again, running the same test.

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use rustls::pki_types::PrivateKeyDer;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use stead_client::{Backoff, Client, ClientConfig, ClientEvent, WebSocketRoute};
use stead_protocol::codec::{Frame, websocket};
use stead_protocol::handshake::{Build, Capabilities, ClientKind, PROTOCOL_MAJOR, ServerHello};
use stead_protocol::request::{Outcome, RequestBody, Response, ResponseBody};
use stead_protocol::{ControlFrame, Nonce, Ulid};
use tungstenite::handshake::server::{Request, Response as HttpResponse};
use tungstenite::protocol::frame::coding::{Data, OpCode};
use tungstenite::{Message, WebSocket};

/// How long a test waits for something that must happen.
const PATIENCE: Duration = Duration::from_secs(25);

/// Tells this binary that it is the client's process: the URL of the Route.
const ROUTE_URL: &str = "STEAD_TEST_ROUTE_URL";
/// The Route's own proxy, if it has one.
const ROUTE_PROXY: &str = "STEAD_TEST_ROUTE_PROXY";

fn build() -> Build {
    Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    }
}

fn environment_id() -> Ulid {
    "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()
}

/// A client of `route` that tries again at once.
fn connect(route: WebSocketRoute) -> Client {
    let config = ClientConfig::local(build(), ClientKind::Stead);
    let backoff = Backoff {
        initial: Duration::from_millis(1),
        max: Duration::from_millis(1),
    };
    Client::with_dialer(config, backoff, move || Ok(route.connect()))
}

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

/// Steady's end of a connection.
struct ServerEnd {
    socket: WebSocket<Box<dyn Stream>>,
    /// The path that the client asked for.
    path: String,
    tcp: TcpStream,
}

impl ServerEnd {
    fn accept(tcp: TcpStream, tls: Option<Arc<ServerConfig>>) -> Option<Self> {
        let stream: Box<dyn Stream> = match tls {
            Some(tls) => Box::new(StreamOwned::new(
                ServerConnection::new(tls).unwrap(),
                tcp.try_clone().unwrap(),
            )),
            None => Box::new(tcp.try_clone().unwrap()),
        };
        let mut path = String::new();
        let note_path = |request: &Request, response: HttpResponse| {
            path = request.uri().to_string();
            Ok(response)
        };
        let socket = tungstenite::accept_hdr(stream, note_path).ok()?;
        Some(Self { socket, path, tcp })
    }

    fn send(&mut self, frame: ControlFrame) {
        let websocket::Message::Text(json) = websocket::encode(&Frame::Control(frame)).unwrap()
        else {
            panic!("a control frame is a text message");
        };
        self.socket.send(Message::text(json)).unwrap();
    }

    fn receive(&mut self) -> ControlFrame {
        let message = self.socket.read().unwrap();
        let Message::Text(json) = message else {
            panic!("not a text message: {message:?}");
        };
        match websocket::decode(websocket::Message::Text(json.to_string())).unwrap() {
            Frame::Control(frame) => frame,
            frame => panic!("not a control frame: {frame:?}"),
        }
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

    /// Reads a ping request, and answers it.
    fn answer_ping(&mut self) {
        let ControlFrame::Request(request) = self.receive() else {
            panic!("not a request");
        };
        assert_eq!(request.body, RequestBody::Ping);
        self.send(ControlFrame::Response(Response {
            id: request.id,
            outcome: Outcome::Result(ResponseBody::Pong),
        }));
    }

    /// Ends the connection without a word.
    fn cut(self) {
        self.tcp.shutdown(Shutdown::Both).unwrap();
    }
}

/// A server on loopback. It hands over each connection once `accept` has.
fn listen<T: Send + 'static>(
    accept: impl Fn(TcpStream) -> Option<T> + Send + 'static,
) -> (SocketAddr, Receiver<T>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (accepted, connections) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            // Now, because macOS refuses it once the client has closed the connection.
            if stream.set_read_timeout(Some(PATIENCE)).is_err() {
                continue;
            }
            if let Some(connection) = accept(stream)
                && accepted.send(connection).is_err()
            {
                return;
            }
        }
    });
    (address, connections)
}

/// A Steady that listens without TLS.
fn steady() -> (SocketAddr, Receiver<ServerEnd>) {
    listen(|tcp| ServerEnd::accept(tcp, None))
}

/// The TLS of a server called `steady.test` and `localhost`, and its certificate, which is its own
/// authority.
fn tls() -> (Arc<ServerConfig>, String) {
    let names = ["steady.test", "localhost"].map(str::to_owned);
    let certified = rcgen::generate_simple_self_signed(names).unwrap();
    let key = PrivateKeyDer::Pkcs8(certified.signing_key.serialize_der().into());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .unwrap();
    (Arc::new(config), certified.cert.pem())
}

/// A Steady behind TLS.
struct TlsSteady {
    address: SocketAddr,
    connections: Receiver<ServerEnd>,
    /// The file with its certificate.
    certificate: PathBuf,
}

impl TlsSteady {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let (tls, pem) = tls();
        let file = format!(
            "stead-websocket-{}-{}.pem",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let certificate = std::env::temp_dir().join(file);
        std::fs::write(&certificate, pem).unwrap();
        let (address, connections) =
            listen(move |tcp| ServerEnd::accept(tcp, Some(Arc::clone(&tls))));
        Self {
            address,
            connections,
            certificate,
        }
    }
}

impl Drop for TlsSteady {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.certificate);
    }
}

/// Reads an HTTP head, up to and with its empty line.
fn read_head(mut stream: impl Read) -> io::Result<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    Ok(String::from_utf8(head).unwrap())
}

/// An HTTP CONNECT proxy that takes every tunnel to `target`, whatever it is asked for, as if it
/// were the one that can resolve the name. It gives each request it got.
fn proxy_to(target: SocketAddr) -> (SocketAddr, Receiver<String>) {
    listen(move |mut client| {
        let request = read_head(&client).ok()?;
        client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").unwrap();
        let server = TcpStream::connect(target).unwrap();
        for (mut from, mut to) in [
            (client.try_clone().unwrap(), server.try_clone().unwrap()),
            (server, client),
        ] {
            thread::spawn(move || {
                let _ = io::copy(&mut from, &mut to);
                let _ = to.shutdown(Shutdown::Both);
            });
        }
        Some(request)
    })
}

fn accept<T>(connections: &Receiver<T>) -> T {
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

/// The Route to connect to, in the client's process.
fn route_from_parent() -> Option<WebSocketRoute> {
    let route = WebSocketRoute::new(std::env::var(ROUTE_URL).ok()?);
    Some(match std::env::var(ROUTE_PROXY) {
        Ok(proxy) => route.with_proxy(proxy),
        Err(_) => route,
    })
}

/// The client's process: it connects, asks, and gets the answer. It says whether this is it.
fn is_client_process() -> bool {
    let Some(route) = route_from_parent() else {
        return false;
    };
    let client = connect(route);
    assert_connected(&client);
    let request_id = client.request(RequestBody::Ping);
    assert_eq!(
        next_event(&client),
        ClientEvent::Response {
            request_id,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
    true
}

/// Runs `test` again as the client's process, with no other proxy variables than those in `vars`.
fn client_process(test: &str, url: &str, vars: &[(&str, &str)]) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--exact", test, "--nocapture"]);
    for name in ["https_proxy", "all_proxy", "no_proxy", "SSL_CERT_DIR"] {
        command
            .env_remove(name)
            .env_remove(name.to_ascii_uppercase());
    }
    command.env(ROUTE_URL, url).envs(vars.iter().copied());
    command.spawn().unwrap()
}

#[test]
fn a_wss_route_goes_through_the_proxy_that_the_environment_names() {
    if is_client_process() {
        return;
    }
    let steady = TlsSteady::new();
    let (proxy, requests) = proxy_to(steady.address);
    let mut client = client_process(
        "a_wss_route_goes_through_the_proxy_that_the_environment_names",
        // Only the proxy knows where this is.
        "wss://steady.test",
        &[
            ("HTTPS_PROXY", &format!("http://me:s%40fe@{proxy}")),
            ("SSL_CERT_FILE", steady.certificate.to_str().unwrap()),
        ],
    );
    let mut server = accept(&steady.connections);
    assert_eq!(server.path, "/ws");
    server.shake_hands();
    server.answer_ping();
    assert!(client.wait().unwrap().success());
    // The credentials are `me:s@fe`.
    assert_eq!(
        accept(&requests),
        "CONNECT steady.test:443 HTTP/1.1\r\n\
         Host: steady.test:443\r\n\
         Proxy-Authorization: Basic bWU6c0BmZQ==\r\n\r\n"
    );
}

/// Nothing listens there.
const DEAD_PROXY: &str = "http://127.0.0.1:1";

#[test]
fn a_routes_own_proxy_overrides_the_environment() {
    if is_client_process() {
        return;
    }
    let steady = TlsSteady::new();
    let (proxy, requests) = proxy_to(steady.address);
    let mut client = client_process(
        "a_routes_own_proxy_overrides_the_environment",
        "wss://steady.test:8443/stead/ws",
        &[
            (ROUTE_PROXY, &format!("http://{proxy}")),
            ("HTTPS_PROXY", DEAD_PROXY),
            ("NO_PROXY", "*"),
            ("SSL_CERT_FILE", steady.certificate.to_str().unwrap()),
        ],
    );
    let mut server = accept(&steady.connections);
    assert_eq!(server.path, "/stead/ws");
    server.shake_hands();
    server.answer_ping();
    assert!(client.wait().unwrap().success());
    assert_eq!(
        accept(&requests),
        "CONNECT steady.test:8443 HTTP/1.1\r\nHost: steady.test:8443\r\n\r\n"
    );
}

#[test]
fn a_wss_route_goes_direct_when_it_or_no_proxy_says_so() {
    if is_client_process() {
        return;
    }
    for direct in [(ROUTE_PROXY, "none"), ("NO_PROXY", "localhost")] {
        let steady = TlsSteady::new();
        let mut client = client_process(
            "a_wss_route_goes_direct_when_it_or_no_proxy_says_so",
            &format!("wss://localhost:{}", steady.address.port()),
            &[
                direct,
                ("ALL_PROXY", DEAD_PROXY),
                ("SSL_CERT_FILE", steady.certificate.to_str().unwrap()),
            ],
        );
        let mut server = accept(&steady.connections);
        server.shake_hands();
        server.answer_ping();
        assert!(client.wait().unwrap().success());
    }
}

/// Neither side can read or write either frame in one go, and the server reads nothing until all of
/// its own is out.
#[test]
fn long_frames_cross_over_tls() {
    let long = 8 * 1024 * 1024;
    if let Some(route) = route_from_parent() {
        let client = connect(route);
        assert_connected(&client);
        let request_id = client.request(RequestBody::ThreadCreate {
            cwd: "x".repeat(long),
            title: None,
            options: None,
            workspace: None,
        });
        assert_eq!(
            next_event(&client),
            ClientEvent::Response {
                request_id,
                outcome: Outcome::Result(ResponseBody::Pong),
            }
        );
        return;
    }
    let steady = TlsSteady::new();
    let mut client = client_process(
        "long_frames_cross_over_tls",
        &format!("wss://localhost:{}", steady.address.port()),
        &[("SSL_CERT_FILE", steady.certificate.to_str().unwrap())],
    );
    let mut server = accept(&steady.connections);
    server.shake_hands();
    // Output of a Terminal that the client has just closed, which it ignores.
    server.socket.send(Message::binary(vec![0; long])).unwrap();
    let ControlFrame::Request(request) = server.receive() else {
        panic!("not a request");
    };
    let RequestBody::ThreadCreate { cwd, .. } = request.body else {
        panic!("not the long request");
    };
    assert_eq!(cwd.len(), long);
    server.send(ControlFrame::Response(Response {
        id: request.id,
        outcome: Outcome::Result(ResponseBody::Pong),
    }));
    assert!(client.wait().unwrap().success());
}

/// The certificate is the only thing wrong here: the same server is fine in the tests above.
#[test]
fn a_server_whose_certificate_the_system_does_not_trust_is_not_talked_to() {
    let (tls, _) = tls();
    let (address, talked) =
        listen(move |tcp| Some(ServerEnd::accept(tcp, Some(Arc::clone(&tls))).is_some()));
    let port = address.port();
    let route = WebSocketRoute::new(format!("wss://localhost:{port}")).with_proxy("none");
    let client = connect(route);
    // The certificate can be replaced, so the client tries again.
    assert!(!accept(&talked));
    assert!(!accept(&talked));
    assert!(client.events().try_recv().is_err());
}

/// Asks through `client`, whose connection ends at `server`, and gets the answer.
fn assert_answers(client: &Client, server: &mut ServerEnd) {
    let request_id = client.request(RequestBody::Ping);
    server.answer_ping();
    assert_eq!(
        next_event(client),
        ClientEvent::Response {
            request_id,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
}

#[test]
fn a_ws_route_reaches_loopback_and_a_request_is_sent_again_after_a_drop() {
    let (address, connections) = steady();
    let port = address.port();
    let client = connect(WebSocketRoute::new(format!("ws://localhost:{port}/")));
    let mut first = accept(&connections);
    assert_eq!(first.path, "/ws");
    first.shake_hands();
    assert_connected(&client);
    assert_answers(&client, &mut first);

    let request_id = client.request(RequestBody::Ping);
    first.receive();
    first.cut();
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    let mut second = accept(&connections);
    second.shake_hands();
    assert_connected(&client);
    second.answer_ping();
    assert_eq!(
        next_event(&client),
        ClientEvent::Response {
            request_id,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
}

/// A proxy from the environment can be any machine, and would see everything.
#[test]
fn a_ws_route_takes_no_proxy_from_the_environment() {
    if is_client_process() {
        return;
    }
    let (address, connections) = steady();
    let mut client = client_process(
        "a_ws_route_takes_no_proxy_from_the_environment",
        &format!("ws://{address}"),
        &[("HTTPS_PROXY", DEAD_PROXY), ("ALL_PROXY", DEAD_PROXY)],
    );
    let mut server = accept(&connections);
    server.shake_hands();
    server.answer_ping();
    assert!(client.wait().unwrap().success());
}

#[test]
fn a_ws_route_goes_through_its_own_proxy_when_that_is_on_loopback_too() {
    let (address, connections) = steady();
    let (proxy, requests) = proxy_to(address);
    let route = WebSocketRoute::new(format!("ws://{address}")).with_proxy(proxy.to_string());
    let client = connect(route);
    let mut server = accept(&connections);
    server.shake_hands();
    assert_connected(&client);
    assert_answers(&client, &mut server);
    let request = accept(&requests);
    let start = format!("CONNECT {address} HTTP/1.1\r\n");
    assert!(request.starts_with(&start), "{request}");
}

/// The reason in the client's one event, after which it doesn't try again.
fn why_unreachable(route: WebSocketRoute) -> String {
    let client = connect(route);
    let event = next_event(&client);
    let ClientEvent::Unreachable { reason } = event else {
        panic!("not unreachable: {event:?}");
    };
    let more = client.events().recv_timeout(Duration::from_millis(100));
    assert!(more.is_err(), "{more:?}");
    reason
}

#[test]
fn a_ws_route_beyond_loopback_and_the_tailnet_is_refused() {
    // Addresses for documentation, which nobody has.
    for host in ["203.0.113.7", "[2001:db8::1]"] {
        assert_eq!(
            why_unreachable(WebSocketRoute::new(format!("ws://{host}:7433"))),
            format!(
                "`ws://` isn't encrypted, so it only goes to loopback and tailnet addresses, and \
                 {host} isn't one: use `wss://`"
            )
        );
    }
}

/// The proxy sees everything that `ws://` sends.
#[test]
fn a_ws_route_is_refused_when_its_proxy_is_beyond_loopback_and_the_tailnet() {
    let route = WebSocketRoute::new("ws://127.0.0.1:7433").with_proxy("http://203.0.113.7:3128");
    let reason = why_unreachable(route);
    assert!(reason.contains("203.0.113.7 isn't one"), "{reason}");
}

/// The proxy could lead anywhere, so what it is asked for counts too.
#[test]
fn a_ws_route_beyond_loopback_and_the_tailnet_is_refused_through_a_local_proxy_too() {
    let (address, _connections) = steady();
    let (proxy, requests) = proxy_to(address);
    let route = WebSocketRoute::new("ws://203.0.113.7:7433").with_proxy(proxy.to_string());
    let reason = why_unreachable(route);
    assert!(reason.contains("203.0.113.7 isn't one"), "{reason}");
    assert!(requests.try_recv().is_err());
}

#[test]
fn a_route_that_makes_no_sense_is_final() {
    for url in [
        "https://steady.test",
        "steady.test",
        "wss://",
        "wss:///ws",
        "wss://steady.test:99999",
    ] {
        assert_eq!(
            why_unreachable(WebSocketRoute::new(url)),
            format!("`{url}` isn't a `wss://` or `ws://` URL")
        );
    }
}

#[test]
fn a_proxy_that_stead_cannot_use_is_final_and_its_url_is_not_repeated() {
    for (proxy, reason) in [
        (
            "socks5://me:secret@127.0.0.1:1080",
            "this Route's `proxy` is a `socks5://` URL, but Stead can only go through an \
             `http://` proxy",
        ),
        (
            "http://me:secret@",
            "this Route's `proxy` isn't the URL of an HTTP proxy",
        ),
        ("", "this Route's `proxy` isn't the URL of an HTTP proxy"),
    ] {
        let route = WebSocketRoute::new("wss://steady.test").with_proxy(proxy);
        assert!(!format!("{route:?}").contains("secret"));
        assert_eq!(why_unreachable(route), reason);
    }
}

#[test]
fn a_proxy_that_refuses_the_credentials_is_final() {
    let (proxy, _requests) = listen(|mut client| {
        let request = read_head(&client).ok()?;
        let response = b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n";
        client.write_all(response).unwrap();
        Some(request)
    });
    for (credentials, why) in [
        (
            "",
            "wants a user name and password, which its URL doesn't have",
        ),
        (
            "me:secret@",
            "refuses the user name and password in its URL",
        ),
    ] {
        let route = WebSocketRoute::new("wss://steady.test")
            .with_proxy(format!("http://{credentials}{proxy}"));
        assert_eq!(why_unreachable(route), format!("the proxy {proxy} {why}"));
    }
}

/// Such as a reverse proxy in front of a Steady that is down.
#[test]
fn a_server_or_proxy_that_answers_with_an_error_is_tried_again() {
    let (address, requests) = listen(|mut client| {
        let request = read_head(&client).ok()?;
        let response = b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n";
        client.write_all(response).unwrap();
        Some(request)
    });
    for route in [
        WebSocketRoute::new(format!("ws://{address}")),
        WebSocketRoute::new("wss://steady.test").with_proxy(address.to_string()),
    ] {
        let client = connect(route);
        accept(&requests);
        accept(&requests);
        assert!(client.events().try_recv().is_err());
        drop(client);
        while requests.recv_timeout(Duration::from_millis(100)).is_ok() {}
    }
}

/// The app quits by dropping the client.
#[test]
fn dropping_the_client_does_not_wait_for_a_server_that_does_not_answer() {
    let (address, requests) = listen(|client| Some((read_head(&client).ok()?, client)));
    let client = connect(WebSocketRoute::new(format!("ws://{address}")));
    let (_, mut stream) = accept(&requests);
    let started = Instant::now();
    drop(client);
    assert!(started.elapsed() < Duration::from_secs(5));
    // The connection is closed, not left behind.
    assert_eq!(stream.read(&mut [0]).unwrap(), 0);
}

/// A connected client, and its server.
fn connected() -> (Client, ServerEnd, Receiver<ServerEnd>) {
    let (address, connections) = steady();
    let client = connect(WebSocketRoute::new(format!("ws://{address}")));
    let mut server = accept(&connections);
    server.shake_hands();
    assert_connected(&client);
    (client, server, connections)
}

#[test]
fn a_websocket_ping_is_answered() {
    let (client, mut server, _connections) = connected();
    server.socket.send(Message::Ping("hello?".into())).unwrap();
    assert_eq!(
        server.socket.read().unwrap(),
        Message::Pong("hello?".into())
    );
    assert_answers(&client, &mut server);
}

/// A server can split a message, and put a ping in between.
#[test]
fn a_message_in_fragments_is_one_frame() {
    let (client, mut server, _connections) = connected();
    let request_id = client.request(RequestBody::Ping);
    let ControlFrame::Request(request) = server.receive() else {
        panic!("not a request");
    };
    let json = format!(
        r#"{{"type":"response","id":{},"result":{{"type":"pong"}}}}"#,
        request.id
    );
    let (start, end) = json.split_at(20);
    let part = |json: &str, opcode, is_final| {
        let frame = tungstenite::protocol::frame::Frame::message(
            json.to_owned(),
            OpCode::Data(opcode),
            is_final,
        );
        Message::Frame(frame)
    };
    for message in [
        part(start, Data::Text, false),
        Message::Ping("still there?".into()),
        part(end, Data::Continue, true),
    ] {
        server.socket.send(message).unwrap();
    }
    assert_eq!(
        next_event(&client),
        ClientEvent::Response {
            request_id,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
}

/// The client says why it closes, as it does over the other transports.
#[test]
fn a_message_that_is_no_frame_ends_the_connection_with_the_reason() {
    // The header of a text message that is a byte too long, which is enough to refuse it.
    let too_long = [&[0x81, 127][..], &(16 * 1024 * 1024 + 1_u64).to_be_bytes()].concat();
    for (message, expected) in [
        (&b"\x81\x05hello"[..], "invalid control frame: "),
        (
            &too_long,
            "frame of 16777217 bytes is over the 16777216-byte (16 MiB) limit",
        ),
    ] {
        let (client, mut server, connections) = connected();
        server.tcp.write_all(message).unwrap();
        let frame = server.receive();
        let ControlFrame::ProtocolError { reason } = frame else {
            panic!("not a protocol error: {frame:?}");
        };
        assert!(reason.starts_with(expected), "{reason}");
        assert_eq!(next_event(&client), ClientEvent::Disconnected);
        accept(&connections).shake_hands();
        assert_connected(&client);
    }
}

#[test]
fn a_server_that_closes_gets_a_close_back_and_a_new_connection() {
    let (client, mut server, connections) = connected();
    server.socket.close(None).unwrap();
    assert_eq!(server.socket.read().unwrap(), Message::Close(None));
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    accept(&connections).shake_hands();
    assert_connected(&client);
}
