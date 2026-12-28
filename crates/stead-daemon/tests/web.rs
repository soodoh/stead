//! The network listener of a real Steady, over real TCP connections: `/ws`, the origins it takes,
//! `/pair`, and what it does when `steady.toml` changes.

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::thread;
use std::time::Duration;

use common::process::{Scratch, restart, restarted};
use common::{Home, PATIENCE, build, next_event, wait_for};
use stead_client::{Backoff, Client, ClientConfig, ClientEvent, WebSocketRoute};
use stead_daemon::serve::{Options, RunningSteady};
use stead_protocol::ControlFrame;
use stead_protocol::codec::{Frame, websocket};
use stead_protocol::handshake::{
    Auth, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR, RejectReason,
};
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
    assert!(page.contains("content-type: text/html"), "{page}");
    assert!(page.contains("paste it into the Stead app"), "{page}");
    for path in ["/", "/index.html", "/pair/", "/ws/"] {
        assert_eq!(get(address, path).0, 404, "{path}");
    }
    // A request for the WebSocket that isn't one.
    assert_eq!(get(address, "/ws").0, 400);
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
    let address = addresses()[0];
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
