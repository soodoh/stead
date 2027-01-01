//! The network listener of a real Steady, over real TCP connections: `/ws`, the origins it takes,
//! `/pair`, the web UI, and what it does when `steady.toml` changes.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use common::process::{Scratch, restart, restarted};
use common::{Home, PATIENCE, build, next_event, wait_for};
use sha2::{Digest, Sha256};
use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Ed25519SigningKey, WebSocketRoute};
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::SteadyRequests;
use stead_protocol::ControlFrame;
use stead_protocol::codec::{Frame, websocket};
use stead_protocol::handshake::{
    Auth, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR, RejectReason,
};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::terminal::{TerminalOnExit, TerminalOpen, TerminalSize};
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::{Message, WebSocket};

/// A port that the system picks, on loopback.
const ANY_PORT: &str = "listen = \"127.0.0.1:0\"\n";

/// Where `steady` listens on the network, once it does.
fn address(steady: &RunningSteady) -> SocketAddr {
    wait_for("the network listener", || steady.web_address())
}

/// The browser's end, or another client's, of a WebSocket that the test drives by hand.
struct ByHand(WebSocket<TcpStream>);

impl ByHand {
    /// Asks for `/ws`, with these headers besides the ones that a WebSocket needs. When Steady
    /// refuses, it returns the HTTP status.
    fn connect(address: SocketAddr, headers: &[(&'static str, &str)]) -> Result<Self, u16> {
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut request = format!("ws://{address}/ws").into_client_request().unwrap();
        for (name, value) in headers {
            request.headers_mut().insert(*name, value.parse().unwrap());
        }
        match tungstenite::client(request, stream) {
            Ok((socket, _)) => Ok(Self(socket)),
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))) => {
                Err(response.status().as_u16())
            }
            Err(error) => panic!("{error}"),
        }
    }

    fn send(&mut self, frame: ControlFrame) {
        let websocket::Message::Text(json) = websocket::encode(&Frame::Control(frame)).unwrap()
        else {
            panic!("a control frame is a text message");
        };
        self.0.send(Message::text(json)).unwrap();
    }

    fn receive(&mut self) -> ControlFrame {
        let message = self.0.read().unwrap();
        let Message::Text(json) = message else {
            panic!("not a text message: {message:?}");
        };
        match websocket::decode(websocket::Message::Text(json.to_string())).unwrap() {
            Frame::Control(frame) => frame,
            frame => panic!("not a control frame: {frame:?}"),
        }
    }
}

fn hello(auth: Auth) -> ControlFrame {
    ControlFrame::Hello(Hello {
        protocol_major: PROTOCOL_MAJOR,
        build: build(),
        capabilities: Capabilities::new(),
        client_kind: ClientKind::Stead,
        auth,
    })
}

#[test]
fn ws_speaks_the_protocol_and_refuses_local_auth() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let (_, environment_id) = home.connect();

    let mut client = ByHand::connect(address(&steady), &[]).ok().unwrap();
    let ControlFrame::ServerHello(server) = client.receive() else {
        panic!("Steady speaks first");
    };
    assert_eq!(server.environment_id, environment_id);
    assert_eq!(server.build, build());

    client.send(hello(Auth::Local));
    assert_eq!(
        client.receive(),
        ControlFrame::Rejected {
            reason: RejectReason::LocalAuthNotAllowed
        }
    );
    // It closes as a WebSocket does, so that a browser can tell it from a lost connection.
    assert!(matches!(client.0.read(), Ok(Message::Close(_))));
}

/// The status and the whole answer to a request that isn't for a WebSocket.
fn ask(address: SocketAddr, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let status = answer.split(' ').nth(1).unwrap().parse().unwrap();
    (status, answer)
}

fn get(address: SocketAddr, path: &str) -> (u16, String) {
    ask(
        address,
        &format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n"),
    )
}

#[test]
fn steads_own_client_reaches_ws_and_is_told_that_it_has_to_pair() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let route = WebSocketRoute::new(format!("ws://{}", address(&steady)));
    let config = ClientConfig::local(build(), ClientKind::Stead);
    let client = Client::with_dialer(config, Backoff::default(), move || Ok(route.connect()));
    assert_eq!(
        next_event(&client),
        ClientEvent::Rejected {
            reason: RejectReason::LocalAuthNotAllowed
        }
    );
}

#[test]
fn a_newer_client_on_the_network_is_refused_and_never_upgrades_steady() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let mut client = ByHand::connect(address(&steady), &[]).ok().unwrap();
    client.receive();
    let ControlFrame::Hello(mut newer) = hello(Auth::Local) else {
        unreachable!();
    };
    newer.build.version = "99.0.0".to_owned();
    client.send(ControlFrame::Hello(newer));
    assert!(matches!(
        client.receive(),
        ControlFrame::Rejected {
            reason: RejectReason::BuildMismatch { .. }
        }
    ));
}

#[test]
fn ws_answers_pings_and_a_close_and_names_a_broken_frame() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = address(&steady);

    let mut client = ByHand::connect(address, &[]).ok().unwrap();
    client.receive();
    for payload in ["1", "2"] {
        client.0.send(Message::Ping(payload.into())).unwrap();
        assert_eq!(client.0.read().unwrap(), Message::Pong(payload.into()));
    }
    client.0.close(None).unwrap();
    assert!(matches!(client.0.read(), Ok(Message::Close(_))));
    assert!(matches!(
        client.0.read(),
        Err(tungstenite::Error::ConnectionClosed)
    ));

    let mut client = ByHand::connect(address, &[]).ok().unwrap();
    client.receive();
    client.0.send(Message::text("not JSON")).unwrap();
    assert!(matches!(
        client.receive(),
        ControlFrame::ProtocolError { .. }
    ));
    assert!(matches!(client.0.read(), Ok(Message::Close(_))));
}

/// The client sends more than Steady reads, and must still learn why the connection ends.
#[test]
fn a_message_that_is_too_large_is_refused_with_the_reason() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let mut client = ByHand::connect(address(&steady), &[]).ok().unwrap();
    client.receive();
    // A binary message, masked with zeros. Steady refuses it at its head, and the rest is more than
    // the system holds for a connection, so sending it fails when nobody reads that.
    let len = 24 << 20;
    let mut message = vec![0x82, 0xff];
    message.extend(u64::to_be_bytes(len));
    message.resize(message.len() + 4 + len as usize, 0);
    client.0.get_mut().write_all(&message).unwrap();
    assert!(matches!(
        client.receive(),
        ControlFrame::ProtocolError { .. }
    ));
    assert!(matches!(client.0.read(), Ok(Message::Close(_))));
}

#[test]
fn what_breaks_the_rules_of_web_sockets_is_answered_with_their_own_error() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let mut client = ByHand::connect(address(&steady), &[]).ok().unwrap();
    client.receive();
    // Not masked, as only a server's may be.
    client.0.get_mut().write_all(b"\x81\x02hi").unwrap();
    let Ok(Message::Close(Some(close))) = client.0.read() else {
        panic!("Steady closes the WebSocket");
    };
    assert_eq!(close.code, CloseCode::Protocol);
}

#[test]
fn a_client_that_only_pings_and_never_says_hello_is_closed() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(Options {
        dead_after: Duration::from_millis(500),
        ..home.options()
    });
    let mut client = ByHand::connect(address(&steady), &[]).ok().unwrap();
    client.receive();
    wait_for("the end of the connection", || {
        let sent = client.0.send(Message::Ping("1".into()));
        thread::sleep(Duration::from_millis(50));
        (sent.is_err() || client.0.read().is_err()).then_some(())
    });
}

#[test]
fn a_client_of_ws_that_goes_quiet_is_closed() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(Options {
        dead_after: Duration::from_millis(200),
        ..home.options()
    });
    let mut client = ByHand::connect(address(&steady), &[]).ok().unwrap();
    client.receive();
    assert!(client.0.read().is_err());
}

#[test]
fn only_pages_of_allowed_origins_may_connect_and_the_settings_apply_at_once() {
    let home = Home::new();
    home.configure(&format!(
        "{ANY_PORT}web.allowed_origins = [\"https://one.example.com\"]\n"
    ));
    let steady = home.start(home.options());
    let address = address(&steady);
    let connect = |origin: &str| ByHand::connect(address, &[("origin", origin)]).map(|_| ());

    assert_eq!(connect("https://one.example.com"), Ok(()));
    assert_eq!(connect(&format!("http://{address}")), Ok(()));
    assert_eq!(connect("https://two.example.com"), Err(403));
    assert_eq!(connect("null"), Err(403));

    home.configure(
        "web.allowed_origins = [\"https://two.example.com\"]\n\
         [listen]\naddress = \"127.0.0.1:0\"\npublic_url = \"https://steady.example.com\"\n",
    );
    wait_for("the new origins", || {
        connect("https://two.example.com").ok()
    });
    assert_eq!(connect("https://steady.example.com"), Ok(()));
    assert_eq!(connect("https://one.example.com"), Err(403));
    // The address is the same, so it never stopped listening there.
    assert_eq!(steady.web_address(), Some(address));
}

#[test]
fn pair_is_always_served_and_nothing_else_is_while_the_web_ui_is_off() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = address(&steady);

    let (status, page) = get(address, "/pair");
    assert_eq!(status, 200);
    assert_eq!(header(&page, "content-type"), "text/html; charset=utf-8");
    assert!(page.contains("paste it into the Stead app"), "{page}");
    assert!(page.contains(">Copy link</button>"), "{page}");
    for path in [
        "/",
        "/index.html",
        "/sw.js",
        "/manifest.webmanifest",
        "/threads",
        "/pair/",
        "/ws/",
    ] {
        assert_eq!(get(address, path).0, 404, "{path}");
    }
    // A request for the WebSocket that isn't one.
    assert_eq!(get(address, "/ws").0, 400);
    let mut client = ByHand::connect(address, &[]).ok().unwrap();
    client.receive();
}

/// The value of the header `name` in an answer.
fn header<'a>(answer: &'a str, name: &str) -> &'a str {
    let head = answer.split("\r\n\r\n").next().unwrap();
    head.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
        .unwrap_or_else(|| panic!("no {name} header:\n{answer}"))
}

fn body(answer: &str) -> &str {
    answer.split_once("\r\n\r\n").unwrap().1
}

/// Where `bun run build:web` puts the web UI.
fn dist() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packages/web/dist")
}

/// Passes both with the web UI built and without, since Steady embeds what there was when it was
/// built. `check:test` (CI's Linux and macOS test jobs, and a local `mise run check`) builds it
/// first, so `check:stress` and `check:test-musl` in the same run get it too. CI's separate musl
/// and Linux stress jobs, or a bare `cargo nextest` with no `dist/`, get the placeholder.
#[test]
fn the_web_ui_turns_on_and_off_without_a_restart() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = address(&steady);
    assert_eq!(get(address, "/").0, 404);

    home.configure(&format!("{ANY_PORT}web.enabled = true\n"));
    let app = wait_for("the web UI", || {
        Some(get(address, "/")).filter(|(status, _)| *status == 200)
    })
    .1;
    assert_eq!(header(&app, "content-type"), "text/html; charset=utf-8");
    assert_eq!(header(&app, "cache-control"), "no-cache");
    match fs::read_to_string(dist().join("index.html")) {
        Ok(built) => assert_eq!(body(&app), built),
        Err(_) => assert!(body(&app).contains("The web UI wasn't built"), "{app}"),
    }
    // The app has its own `/pair`, and routes of its own for every path that is no file.
    for path in [
        "/index.html",
        "/pair",
        "/threads",
        "/e/1/t/2?item=3",
        "/assets/gone.js",
    ] {
        let (status, answer) = get(address, path);
        assert_eq!((status, body(&answer)), (200, body(&app)), "{path}");
        assert_eq!(header(&answer, "cache-control"), "no-cache", "{path}");
    }
    // What the build names by its content.
    for entry in fs::read_dir(dist().join("assets")).into_iter().flatten() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        let (status, answer) = get(address, &format!("/assets/{name}"));
        assert_eq!(status, 200, "{name}");
        let cache = header(&answer, "cache-control");
        assert_eq!(cache, "public, max-age=31536000, immutable", "{name}");
    }
    let mut client = ByHand::connect(address, &[]).ok().unwrap();
    client.receive();

    home.configure(ANY_PORT);
    wait_for("the end of the web UI", || {
        (get(address, "/").0 == 404).then_some(())
    });
    assert!(get(address, "/pair").1.contains(">Copy link</button>"));
}

/// Writes these files into `dir`.
fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

/// `steady.toml` with the web UI on, served from `dir`.
fn web_dir(dir: &str) -> String {
    format!("{ANY_PORT}[web]\nenabled = true\ndir = \"{dir}\"\n")
}

#[test]
fn web_dir_is_served_instead_of_the_built_in_files_and_each_kind_is_cached_its_way() {
    let home = Home::new();
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path().join("web");
    write_files(
        &dir,
        &[
            ("index.html", "the app"),
            ("sw.js", "worker"),
            ("manifest.webmanifest", "{}"),
            ("icon.png", "icon"),
            ("assets/index-0a1b2c3d.js", "script"),
            ("assets/index-0a1b2c3d.css", "style"),
            (".env", "secret"),
        ],
    );
    write_files(scratch.path(), &[("outside", "secret")]);
    home.configure(&web_dir(dir.to_str().unwrap()));
    let steady = home.start(home.options());
    let address = address(&steady);

    let immutable = "public, max-age=31536000, immutable";
    for (path, content_type, cache, text) in [
        ("/", "text/html; charset=utf-8", "no-cache", "the app"),
        (
            "/sw.js",
            "text/javascript; charset=utf-8",
            "no-cache",
            "worker",
        ),
        (
            "/manifest.webmanifest",
            "application/manifest+json",
            "no-cache",
            "{}",
        ),
        ("/icon.png", "image/png", "no-cache", "icon"),
        (
            "/assets/index-0a1b2c3d.js",
            "text/javascript; charset=utf-8",
            immutable,
            "script",
        ),
        (
            "/assets/index-0a1b2c3d.css?v=1",
            "text/css; charset=utf-8",
            immutable,
            "style",
        ),
    ] {
        let (status, answer) = get(address, path);
        assert_eq!((status, body(&answer)), (200, text), "{path}");
        assert_eq!(header(&answer, "content-type"), content_type, "{path}");
        assert_eq!(header(&answer, "cache-control"), cache, "{path}");
    }
    // Neither a directory nor what is outside it or hidden in it is a file of the web UI.
    let outside = scratch.path().join("outside");
    let absolute = format!("/{}", outside.display());
    for path in [
        "/assets",
        "/../outside",
        "/assets/../../outside",
        "/.env",
        &absolute,
    ] {
        let (status, answer) = get(address, path);
        assert_eq!((status, body(&answer)), (200, "the app"), "{path}");
    }

    // A change to a file, and then to the setting, count from the next request.
    write_files(&dir, &[("index.html", "the new app")]);
    assert_eq!(body(&get(address, "/").1), "the new app");
    let other = home.paths().config.parent().unwrap().join("user/web");
    write_files(&other, &[("index.html", "another app")]);
    // As the other settings that are paths do, it takes `~`.
    home.configure(&web_dir("~/web"));
    wait_for("the other directory", || {
        (body(&get(address, "/").1) == "another app").then_some(())
    });

    // A directory without an `index.html` is no web UI, such as one that was named by mistake:
    // nothing in it is served. `/pair` still is.
    fs::remove_file(other.join("index.html")).unwrap();
    write_files(&other, &[("notes.txt", "secret")]);
    for (dir, why) in [
        ("web", "`web.dir` must be an absolute path.\n"),
        (other.to_str().unwrap(), "`web.dir` has no index.html.\n"),
    ] {
        home.configure(&web_dir(dir));
        wait_for(why, || (body(&get(address, "/").1) == why).then_some(()));
        for path in ["/", "/notes.txt"] {
            let (status, answer) = get(address, path);
            assert_eq!((status, body(&answer)), (404, why), "{path}");
        }
        let (status, page) = get(address, "/pair");
        assert_eq!(status, 200);
        assert!(page.contains(">Copy link</button>"), "{page}");
    }
}

/// What a browser is told to hold every page to, whatever the answer is.
#[test]
fn every_answer_has_the_security_headers() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = address(&steady);
    let upgrade = "GET /ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                   Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
    let mut stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(PATIENCE)).unwrap();
    stream.write_all(upgrade.as_bytes()).unwrap();
    let mut switched = Vec::new();
    while !switched.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        stream.read_exact(&mut byte).unwrap();
        switched.push(byte[0]);
    }
    let long = format!("GET / HTTP/1.1\r\nCookie: {}", "x".repeat(40_000));
    let elsewhere = "GET / HTTP/1.1\r\nHost: x\r\nOrigin: https://evil.example.com\r\n\r\n";

    let check = |status: u16, answer: &str| {
        let policy = header(answer, "content-security-policy");
        for directive in [
            "default-src 'self'",
            "script-src 'self' ",
            "style-src 'self' ",
            "connect-src 'self' wss:",
            "frame-ancestors 'none'",
        ] {
            assert!(policy.contains(directive), "{status}: {policy}");
        }
        assert!(!policy.contains("unsafe"), "{policy}");
        assert_eq!(header(answer, "referrer-policy"), "no-referrer", "{status}");
    };
    check(101, &String::from_utf8(switched).unwrap());
    for (expected, (status, answer)) in [
        (200, get(address, "/pair")),
        (400, get(address, "/ws")),
        (403, ask(address, elsewhere)),
        (404, get(address, "/")),
        (405, ask(address, "POST / HTTP/1.1\r\nHost: x\r\n\r\n")),
        (431, ask(address, &long)),
    ] {
        assert_eq!(status, expected);
        check(status, &answer);
    }
    home.configure(&format!("{ANY_PORT}web.enabled = true\n"));
    let (status, answer) = wait_for("the web UI", || {
        Some(get(address, "/")).filter(|(status, _)| *status == 200)
    });
    check(status, &answer);
}

/// What is between `<tag>` and `</tag>` in `page`.
fn inside<'a>(page: &'a str, tag: &str) -> &'a str {
    let after = page.split_once(&format!("<{tag}>")).unwrap().1;
    after.split_once(&format!("</{tag}>")).unwrap().0
}

/// The built-in pages have their style and script in them, which the policy names by their
/// hashes. A browser runs neither when a hash is wrong.
#[test]
fn the_policy_lets_the_built_in_page_have_its_style_and_script() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let (_, page) = get(address(&steady), "/pair");
    let policy = header(&page, "content-security-policy");
    for tag in ["style", "script"] {
        let hash = BASE64_STANDARD.encode(Sha256::digest(inside(&page, tag)));
        let allowed = format!("{tag}-src 'self' 'sha256-{hash}'");
        assert!(policy.contains(&allowed), "{allowed} isn't in {policy}");
    }
    // The placeholder page looks the same.
    let placeholder = include_str!("../src/web/placeholder.html");
    assert_eq!(inside(placeholder, "style"), inside(&page, "style"));
    assert!(!placeholder.contains("<script"));
}

#[test]
fn what_is_no_get_request_is_refused_and_a_health_check_that_only_connects_does_no_harm() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = address(&steady);
    drop(TcpStream::connect(address).unwrap());

    let post = "POST /pair HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\nhi";
    let (status, answer) = ask(address, post);
    assert_eq!(status, 405);
    assert!(answer.contains("allow: GET"), "{answer}");
    assert_eq!(ask(address, "\u{16}\u{3}\u{1} hello\r\n\r\n").0, 400);
    let long = format!("GET / HTTP/1.1\r\nCookie: {}", "x".repeat(40_000));
    assert_eq!(ask(address, &long).0, 431);
    assert_eq!(get(address, "/pair").0, 200);
}

#[test]
fn steady_listens_only_where_the_settings_say_and_moves_when_they_change() {
    let home = Home::new();
    let steady = home.start(home.options());
    // Off by default.
    assert_eq!(steady.web_address(), None);

    home.configure(ANY_PORT);
    let first = address(&steady);
    let mut client = ByHand::connect(first, &[]).ok().unwrap();
    client.receive();

    // Another address in the settings, which also is on loopback.
    home.configure("listen = \"0.0.0.0:0\"\n");
    let second = wait_for("the move", || {
        steady.web_address().filter(|address| *address != first)
    });
    let second = SocketAddr::from(([127, 0, 0, 1], second.port()));
    assert_eq!(get(second, "/pair").0, 200);
    assert!(TcpStream::connect(first).is_err());
    // What was open stays so.
    client.0.send(Message::Ping("1".into())).unwrap();
    assert_eq!(client.0.read().unwrap(), Message::Pong("1".into()));

    home.configure("");
    wait_for("the end of listening", || {
        steady.web_address().is_none().then_some(())
    });
    assert!(TcpStream::connect(second).is_err());

    home.configure(ANY_PORT);
    let third = address(&steady);
    drop(steady);
    // Nothing is left of it, neither the listener nor the connection.
    assert!(TcpStream::connect(third).is_err());
    assert!(client.0.read().is_err());
}

#[test]
fn an_address_that_is_taken_is_bound_once_it_is_free() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let wanted = taken.local_addr().unwrap();
    let home = Home::new();
    home.configure(&format!("listen = \"{wanted}\"\n"));
    let steady = home.start(home.options());
    // It started all the same.
    let _local = home.connect();
    assert_eq!(steady.web_address(), None);
    drop(taken);
    assert_eq!(address(&steady), wanted);
    assert_eq!(get(wanted, "/pair").0, 200);
}

#[test]
fn a_restart_in_place_listens_on_the_same_address_again() {
    let mut scratch = Scratch::new();
    let config = scratch.home().join("config");
    fs::create_dir_all(&config).unwrap();
    let file = config.join("steady.toml");
    fs::write(&file, ANY_PORT).unwrap();
    scratch.serve();
    let addresses = || -> Vec<SocketAddr> {
        let lines = scratch.log_lines();
        let fields = lines.iter().map(|line| &line["fields"]);
        fields
            .filter(|fields| fields["message"] == "listening on the network")
            .map(|fields| fields["address"].as_str().unwrap().parse().unwrap())
            .collect()
    };
    let address = wait_for("the network listener", || addresses().first().copied());
    fs::write(&file, format!("listen = \"{address}\"\n")).unwrap();
    wait_for("the port in the settings", || {
        (addresses().len() == 2).then_some(())
    });

    let mut open = ByHand::connect(address, &[]).ok().unwrap();
    open.receive();
    let steady = scratch.copy_steady();
    assert_eq!(restart(&scratch.connect(), &steady), restarted());
    assert!(open.0.read().is_err());
    // It may have to wait for a moment, while the old connection goes away.
    wait_for("the listener after the restart", || {
        (addresses().len() == 3).then_some(())
    });
    assert_eq!(addresses(), [address; 3]);
    assert_eq!(get(address, "/pair").0, 200);
}

#[test]
fn paired_device_over_ws_subscribes_and_exchanges_stream_frames() {
    let home = Home::new();
    home.configure(&format!("{ANY_PORT}[terminal]\nshell = \"/bin/sh\"\n"));
    let steady = home.start(Options {
        requests: std::sync::Arc::new(SteadyRequests),
        ..home.options()
    });
    let address = address(&steady);
    let (local, env_id) = home.connect();

    // Mint a code locally and pair a Device over `/ws`.
    let mint_req = local.request(RequestBody::PairMint);
    let Outcome::Result(ResponseBody::PairMinted { code, .. }) = common::outcome(&local, mint_req)
    else {
        panic!("expected PairMinted");
    };
    let key = Ed25519SigningKey::from_seed([0x77; 32]);
    let route = WebSocketRoute::new(format!("ws://{address}"));
    let pair_config = ClientConfig::pair(
        build(),
        ClientKind::Stead,
        code,
        "ws-stream-test".parse().unwrap(),
        key.clone(),
    )
    .with_pinned_environment_id(env_id);
    let pairing = Client::with_dialer(pair_config, Backoff::default(), {
        let route = route.clone();
        move || Ok(route.connect())
    });
    let ClientEvent::Paired { device_id } = next_event(&pairing) else {
        panic!("expected Paired");
    };
    assert_eq!(
        next_event(&pairing),
        ClientEvent::Connected {
            environment_id: env_id
        }
    );
    drop(pairing);

    // Open a real `/ws` session with `device` auth, subscribe to the Environment index, and
    // exchange binary Terminal stream frames in both directions over `/ws`.
    let device_config = ClientConfig::device(build(), ClientKind::Stead, device_id, key)
        .with_pinned_environment_id(env_id);
    let ws_client = Client::with_dialer(device_config, Backoff::default(), move || {
        Ok(route.connect())
    });
    assert_eq!(
        next_event(&ws_client),
        ClientEvent::Connected {
            environment_id: env_id
        }
    );

    let index_sub = ws_client.subscribe_environment_index();
    assert_eq!(
        next_event(&ws_client),
        ClientEvent::Subscribed {
            subscription_id: index_sub,
        }
    );
    assert!(matches!(
        next_event(&ws_client),
        ClientEvent::EnvironmentIndexSnapshot {
            subscription_id,
            ..
        } if subscription_id == index_sub
    ));

    let open = ws_client.request(RequestBody::TerminalOpen(Box::new(TerminalOpen {
        cwd: Some(home.root().to_string_lossy().into_owned()),
        command: Some(
            "while IFS= read -r line; do printf 'ws-echo:%s\\n' \"$line\"; done".to_owned(),
        ),
        on_exit: TerminalOnExit::Close,
        ephemeral: true,
        ..TerminalOpen::default()
    })));
    let Outcome::Result(ResponseBody::TerminalOpened { terminal_id }) =
        common::outcome(&ws_client, open)
    else {
        panic!("expected TerminalOpened");
    };

    let term_sub =
        ws_client.attach_terminal(terminal_id.clone(), TerminalSize::new(80, 24).unwrap());
    loop {
        if let ClientEvent::TerminalAttached {
            subscription_id, ..
        } = next_event(&ws_client)
            && subscription_id == term_sub
        {
            break;
        }
    }

    // Send binary stream input over `/ws` and verify binary stream output comes back over `/ws`.
    ws_client.terminal_input(term_sub, b"ping-over-ws\n");
    let mut output = Vec::new();
    loop {
        if let ClientEvent::TerminalOutput {
            subscription_id,
            bytes,
        } = next_event(&ws_client)
            && subscription_id == term_sub
        {
            output.extend_from_slice(&bytes);
            if String::from_utf8_lossy(&output).contains("ws-echo:ping-over-ws") {
                break;
            }
        }
    }

    let close = ws_client.request(RequestBody::TerminalClose { terminal_id });
    assert_eq!(
        common::outcome(&ws_client, close),
        Outcome::Result(ResponseBody::TerminalClosed)
    );
}
