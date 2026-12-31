//! `environments.toml` parsing, validation, multi-Route failover, and Environment id pinning.

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use stead_client::{
    Backoff, Client, ClientConfig, ClientEvent, Connection, DeviceSigner, Ed25519SigningKey,
    Environment, EnvironmentConnectError, Environments, EnvironmentsError, Keepalive, Route,
    RouteDialer, SshRoute, WebSocketRoute, environments_path,
};
use stead_protocol::codec::{Frame, length_prefixed, websocket};
use stead_protocol::handshake::{
    Auth, Build, Capabilities, ClientKind, PROTOCOL_MAJOR, RejectReason, ServerHello, Upgrade,
    device_auth_challenge,
};
use stead_protocol::request::{Outcome, RequestBody, Response, ResponseBody};
use stead_protocol::{ControlFrame, Ed25519PublicKey, Ed25519Signature, Nonce, Ulid};
use tungstenite::{Message, WebSocket};

const ENV_A: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const ENV_B: &str = "01KCRT0000ENVB000000000002";
const ENV_C: &str = "01KCRT0000ENVC000000000003";
const DEVICE_A: &str = "01KCRT0000DEVC000000000001";
const PATIENCE: Duration = Duration::from_secs(25);
const NEVER: Duration = Duration::from_secs(3600);

fn scratch_dir(name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "stead-environments-{name}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn default_environments_path_ends_with_environments_toml() {
    assert!(environments_path().unwrap().ends_with("environments.toml"));
}

#[test]
fn missing_environments_file_loads_as_empty_catalog() {
    let dir = scratch_dir("missing");
    let loaded = Environments::load(&dir.join("environments.toml")).unwrap();
    assert!(loaded.is_empty());
    assert_eq!(loaded.len(), 0);
    assert!(loaded.get("local").is_none());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn parses_environments_toml_preserving_order_and_all_route_forms() {
    let toml = format!(
        r#"
[environments.docker-host]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.docker-host.routes]]
url = "wss://stead.ts.diloreto.com"
proxy = "http://me:s%40fe@proxy.corp:3128"

[[environments.docker-host.routes]]
ssh = "docker-host"
remote_command = "docker exec -i steady steady bridge"

[[environments.docker-host.routes]]
url = "ws://100.64.0.5:7333"
proxy = "none"

[environments.vps]
environment_id = "{ENV_B}"
notify = false
routes = [
    "ssh:me@vps",
    "ssh://me@vps:2222",
    {{ ssh = "backup-vps" }},
]
"#
    );

    let dir = scratch_dir("valid");
    let path = dir.join("environments.toml");
    fs::write(&path, &toml).unwrap();
    let loaded = Environments::load(&path).unwrap();
    assert_eq!(loaded.len(), 2);

    let names: Vec<&str> = loaded.iter().map(|env| env.name.as_str()).collect();
    assert_eq!(names, ["docker-host", "vps"]);

    let docker_host = loaded.get("docker-host").unwrap();
    assert_eq!(
        docker_host,
        &Environment {
            name: "docker-host".to_owned(),
            environment_id: ENV_A.parse::<Ulid>().unwrap(),
            device_id: Some(DEVICE_A.parse::<Ulid>().unwrap()),
            notify: true,
            routes: vec![
                Route::WebSocket(
                    WebSocketRoute::new("wss://stead.ts.diloreto.com")
                        .with_proxy("http://me:s%40fe@proxy.corp:3128")
                ),
                Route::Ssh(
                    SshRoute::new("docker-host")
                        .with_remote_command("docker exec -i steady steady bridge")
                ),
                Route::WebSocket(WebSocketRoute::new("ws://100.64.0.5:7333").with_proxy("none")),
            ],
        }
    );
    // Debug output never exposes a proxy password.
    assert!(!format!("{loaded:?}").contains("s%40fe"));

    let vps = loaded.get("vps").unwrap();
    assert_eq!(vps.environment_id, ENV_B.parse::<Ulid>().unwrap());
    assert_eq!(vps.device_id, None);
    assert!(!vps.notify);
    assert_eq!(
        vps.routes,
        vec![
            Route::Ssh(SshRoute::new("me@vps")),
            Route::Ssh(SshRoute::new("ssh://me@vps:2222")),
            Route::Ssh(SshRoute::new("backup-vps")),
        ]
    );
    assert_eq!(SshRoute::new("me@vps").remote_command(), "steady bridge");

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn parses_shorthand_websocket_routes_and_empty_file() {
    let empty: Environments = "".parse().unwrap();
    assert!(empty.is_empty());

    let toml = format!(
        r#"
[environments.remote]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"
routes = ["wss://steady.example.com", "ws://127.0.0.1:7333", "ws://steady.ts.net:7333"]
"#
    );
    let loaded: Environments = toml.parse().unwrap();
    let env = loaded.get("remote").unwrap();
    assert_eq!(
        env.routes,
        vec![
            Route::WebSocket(WebSocketRoute::new("wss://steady.example.com")),
            Route::WebSocket(WebSocketRoute::new("ws://127.0.0.1:7333")),
            Route::WebSocket(WebSocketRoute::new("ws://steady.ts.net:7333")),
        ]
    );
}

#[test]
fn rejects_invalid_environments_toml_entries() {
    let cases = [
        (
            "reserved local name",
            format!(
                r#"
[environments.local]
environment_id = "{ENV_A}"
routes = ["ssh:host"]
"#
            ),
            "local",
        ),
        (
            "reserved LOCAL name case-insensitively",
            format!(
                r#"
[environments.Local]
environment_id = "{ENV_A}"
routes = ["ssh:host"]
"#
            ),
            "local",
        ),
        (
            "empty name",
            format!(
                r#"
[environments.""]
environment_id = "{ENV_A}"
routes = ["ssh:host"]
"#
            ),
            "empty",
        ),
        (
            "empty routes",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"
routes = []
"#
            ),
            "at least one Route",
        ),
        (
            "websocket route without device_id",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"
routes = ["wss://steady.example.com"]
"#
            ),
            "device_id",
        ),
        (
            "empty ssh remote_command",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"

[[environments.vps.routes]]
ssh = "vps"
remote_command = ""
"#
            ),
            "remote_command",
        ),
        (
            "whitespace-only ssh remote_command",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"

[[environments.vps.routes]]
ssh = "vps"
remote_command = "   "
"#
            ),
            "remote_command",
        ),
        (
            "empty ssh destination",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"
routes = ["ssh:"]
"#
            ),
            "SSH",
        ),
        (
            "route with both ssh and url",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.vps.routes]]
ssh = "vps"
url = "wss://steady.example.com"
"#
            ),
            "ssh",
        ),
        (
            "route with neither ssh nor url",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"

[[environments.vps.routes]]
remote_command = "steady bridge"
"#
            ),
            "ssh",
        ),
        (
            "ssh route with proxy",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"

[[environments.vps.routes]]
ssh = "vps"
proxy = "none"
"#
            ),
            "proxy",
        ),
        (
            "websocket route with remote_command",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.vps.routes]]
url = "wss://steady.example.com"
remote_command = "steady bridge"
"#
            ),
            "remote_command",
        ),
        (
            "ws route to non-tailnet literal ip",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"
routes = ["ws://203.0.113.7:7333"]
"#
            ),
            "ws://",
        ),
        (
            "invalid route shorthand scheme",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"
routes = ["https://steady.example.com"]
"#
            ),
            "wss://",
        ),
        (
            "unknown field in environment",
            format!(
                r#"
[environments.vps]
environment_id = "{ENV_A}"
routes = ["ssh:vps"]
bogus = true
"#
            ),
            "bogus",
        ),
    ];

    for (label, toml, needle) in cases {
        let err = toml
            .parse::<Environments>()
            .expect_err(&format!("expected error for {label}"));
        let text = err.to_string();
        assert!(
            text.contains(needle),
            "{label}: expected `{needle}` in `{text}`"
        );
    }
}

#[test]
fn config_errors_never_leak_proxy_passwords() {
    let secret = "super-secret-proxy-password-987654";
    let cases = [
        // Invalid proxy scheme.
        format!(
            r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.vps.routes]]
url = "wss://steady.example.com"
proxy = "socks5://me:{secret}@127.0.0.1:1080"
"#
        ),
        // Empty proxy string.
        format!(
            r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.vps.routes]]
url = "wss://steady.example.com"
proxy = ""
"#
        ),
        // ws:// with non-tailnet proxy carrying a password.
        format!(
            r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.vps.routes]]
url = "ws://127.0.0.1:7333"
proxy = "http://me:{secret}@203.0.113.7:3128"
"#
        ),
        // Unknown key right next to a valid proxy with password (TOML snippet must not be quoted).
        format!(
            r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.vps.routes]]
url = "wss://steady.example.com"
proxy = "http://me:{secret}@proxy.corp:3128"
unknown_key = true
"#
        ),
        // Syntax error on the proxy line itself.
        format!(
            r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.vps.routes]]
url = "wss://steady.example.com"
proxy = "http://me:{secret}@proxy.corp:3128
"#
        ),
        // Mistyped/schemeless proxy values where `://` follows credentials.
        format!(
            r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.vps.routes]]
url = "wss://steady.example.com"
proxy = "me:{secret}@http://proxy.corp:3128"
"#
        ),
        format!(
            r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.vps.routes]]
url = "wss://steady.example.com"
proxy = "me:{secret}://x@proxy.corp:3128"
"#
        ),
        format!(
            r#"
[environments.vps]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.vps.routes]]
url = "wss://steady.example.com"
proxy = "://me:{secret}@proxy.corp:3128"
"#
        ),
    ];

    for toml in cases {
        let err: EnvironmentsError = toml.parse::<Environments>().unwrap_err();
        let display = err.to_string();
        let debug = format!("{err:?}");
        assert!(
            !display.contains(secret),
            "display leaked secret: {display}"
        );
        assert!(!debug.contains(secret), "debug leaked secret: {debug}");
    }

    // Programmatic `Client::connect_environment` and `Client::connect_websocket` errors must also
    // keep credentials out of `InvalidRoute` and `ClientEvent::Unreachable`.
    let base = ClientConfig::local(build(), ClientKind::Stead);
    let signer: Arc<dyn DeviceSigner> = Arc::new(Ed25519SigningKey::from_seed(
        [0x44; Ed25519SigningKey::SEED_LEN],
    ));
    for proxy in [
        format!("me:{secret}@http://proxy.corp:3128"),
        format!("me:{secret}://x@proxy.corp:3128"),
    ] {
        let env = Environment {
            name: "vps".to_owned(),
            environment_id: env_a(),
            device_id: Some(device_a()),
            notify: true,
            routes: vec![Route::WebSocket(
                WebSocketRoute::new("wss://steady.example.com").with_proxy(proxy.clone()),
            )],
        };
        let err = Client::connect_environment(base.clone(), &env, Some(Arc::clone(&signer)))
            .err()
            .expect("invalid proxy must fail");
        assert!(
            !err.to_string().contains(secret) && !format!("{err:?}").contains(secret),
            "connect_environment leaked secret: {err:?}"
        );

        let ws_client = Client::connect_websocket(
            base.clone(),
            WebSocketRoute::new("wss://steady.example.com").with_proxy(proxy),
        );
        let ClientEvent::Unreachable { reason } = next_event(&ws_client) else {
            panic!("expected Unreachable");
        };
        assert!(
            !reason.contains(secret),
            "ClientEvent::Unreachable leaked secret: {reason}"
        );
    }

    // Rejected Environment names with control characters must escape them in error text.
    let escape_toml = format!(
        r#"
[environments."\u001b[31mred"]
environment_id = "{ENV_A}"
routes = ["ssh:vps"]
"#
    );
    let err = escape_toml.parse::<Environments>().unwrap_err();
    let text = err.to_string();
    assert!(!text.contains('\u{001b}'), "raw ESC leaked in `{text}`");
    assert!(text.contains("control characters"), "{text}");
}

fn build() -> Build {
    Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    }
}

fn env_a() -> Ulid {
    ENV_A.parse().unwrap()
}

fn env_b() -> Ulid {
    ENV_B.parse().unwrap()
}

fn env_c() -> Ulid {
    ENV_C.parse().unwrap()
}

fn device_a() -> Ulid {
    DEVICE_A.parse().unwrap()
}

fn next_event(client: &Client) -> ClientEvent {
    client
        .events()
        .recv_timeout(PATIENCE)
        .expect("the client emits an event")
}

fn accept<T>(connections: &Receiver<T>) -> T {
    connections
        .recv_timeout(PATIENCE)
        .expect("the client connects")
}

/// Sets `stream`'s read timeout, ignoring macOS's `EINVAL` once the peer has closed the
/// socket (even with unread bytes still buffered).
fn set_unix_read_timeout(stream: &UnixStream, timeout: Option<Duration>) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while propagating zero-duration and other errors"
    )]
    match stream.set_read_timeout(timeout) {
        Err(err) if err.kind() == ErrorKind::InvalidInput && err.raw_os_error().is_some() => Ok(()),
        result => result,
    }
}

struct LengthPrefixedServer {
    stream: UnixStream,
    decoder: length_prefixed::Decoder,
}

impl LengthPrefixedServer {
    fn send(&mut self, frame: ControlFrame) {
        let bytes = length_prefixed::encode(&Frame::Control(frame)).unwrap();
        self.stream.write_all(&bytes).unwrap();
    }

    fn try_receive(&mut self) -> Option<ControlFrame> {
        set_unix_read_timeout(&self.stream, Some(PATIENCE)).unwrap();
        let mut buf = [0; 4096];
        loop {
            match self.decoder.next_frame().unwrap() {
                Some(Frame::Control(frame)) => return Some(frame),
                Some(frame) => panic!("not a control frame: {frame:?}"),
                None => {}
            }
            match self.stream.read(&mut buf) {
                Ok(0) => return None,
                Ok(read) => self.decoder.push(&buf[..read]),
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
                    ) =>
                {
                    return None;
                }
                Err(err) => panic!("read failed: {err}"),
            }
        }
    }

    fn receive(&mut self) -> ControlFrame {
        self.try_receive()
            .expect("the client sent a frame before closing")
    }

    fn send_server_hello(&mut self, environment_id: Ulid, nonce: Nonce) {
        self.send(ControlFrame::ServerHello(ServerHello {
            protocol_major: PROTOCOL_MAJOR,
            build: build(),
            environment_id,
            capabilities: Capabilities::new(),
            nonce,
        }));
    }

    fn shake_hands(&mut self, environment_id: Ulid) -> Auth {
        self.send_server_hello(environment_id, Nonce::from_bytes([7; Nonce::LEN]));
        let ControlFrame::Hello(hello) = self.receive() else {
            panic!("expected hello");
        };
        self.send(ControlFrame::Welcome { device_id: None });
        hello.auth
    }

    fn answer_ping(&mut self) {
        let ControlFrame::Request(request) = self.receive() else {
            panic!("expected request");
        };
        assert_eq!(request.body, RequestBody::Ping);
        self.send(ControlFrame::Response(Response {
            id: request.id,
            outcome: Outcome::Result(ResponseBody::Pong),
        }));
    }
}

fn unix_route(
    label: &str,
    index: usize,
    log: Arc<Mutex<Vec<usize>>>,
) -> (RouteDialer, Receiver<LengthPrefixedServer>) {
    let (tx, rx) = mpsc::channel();
    let dialer = RouteDialer::new(label, move || {
        log.lock().unwrap().push(index);
        let (ours, theirs) = UnixStream::pair()?;
        tx.send(LengthPrefixedServer {
            stream: theirs,
            decoder: length_prefixed::Decoder::new(),
        })
        .map_err(|_| io::Error::from(ErrorKind::ConnectionRefused))?;
        Ok(Connection::unix(ours)?.with_keepalive(Keepalive {
            ping_after: NEVER,
            dead_after: NEVER,
        }))
    });
    (dialer, rx)
}

#[derive(Debug)]
struct CountingSigner {
    inner: Ed25519SigningKey,
    signs: Arc<AtomicUsize>,
}

impl DeviceSigner for CountingSigner {
    fn public_key(&self) -> Ed25519PublicKey {
        self.inner.public_key()
    }

    fn sign(&self, message: &[u8]) -> Ed25519Signature {
        self.signs.fetch_add(1, Ordering::Relaxed);
        self.inner.sign(message)
    }
}

#[test]
fn failover_tries_routes_in_order_without_waiting_for_backoff() {
    let attempts = Arc::new(Mutex::new(Vec::new()));

    // Route 0 fails synchronously in dial().
    let log0 = Arc::clone(&attempts);
    let route0 = RouteDialer::new("route-0", move || {
        log0.lock().unwrap().push(0);
        Err(io::Error::from(ErrorKind::ConnectionRefused))
    });

    // Route 1 opens a transport that drops before server_hello.
    let (route1, conns1) = unix_route("route-1", 1, Arc::clone(&attempts));
    // Route 2 opens and completes the handshake.
    let (route2, conns2) = unix_route("route-2", 2, Arc::clone(&attempts));

    // A 30-second backoff proves failover within one pass does not wait for backoff.
    let huge_backoff = Backoff {
        initial: Duration::from_secs(30),
        max: Duration::from_secs(30),
    };
    let config =
        ClientConfig::local(build(), ClientKind::Stead).with_pinned_environment_id(env_a());
    let started = Instant::now();
    let client = Client::with_routes(config, huge_backoff, None, vec![route0, route1, route2]);

    // Drop Route 1 before greeting.
    drop(accept(&conns1));

    // Route 2 succeeds immediately.
    let mut server2 = accept(&conns2);
    server2.shake_hands(env_a());
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected {
            environment_id: env_a(),
        }
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "failover waited for backoff"
    );

    let ping = client.request(RequestBody::Ping);
    server2.answer_ping();
    assert_eq!(
        next_event(&client),
        ClientEvent::Response {
            request_id: ping,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
    assert_eq!(*attempts.lock().unwrap(), [0, 1, 2]);
}

#[test]
fn failover_backs_off_between_passes_and_retries_in_order_after_an_open_drop() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let (route0, conns0) = unix_route("route-0", 0, Arc::clone(&attempts));
    let (route1, conns1) = unix_route("route-1", 1, Arc::clone(&attempts));

    let backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(20),
    };
    let config =
        ClientConfig::local(build(), ClientKind::Stead).with_pinned_environment_id(env_a());
    let client = Client::with_routes(config, backoff, None, vec![route0, route1]);

    // Pass 1: both Routes drop before handshake.
    drop(accept(&conns0));
    drop(accept(&conns1));

    // Pass 2: Route 0 drops again, Route 1 succeeds.
    drop(accept(&conns0));
    let mut server1 = accept(&conns1);
    server1.shake_hands(env_a());
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected {
            environment_id: env_a(),
        }
    );

    // Queue a request, then drop the open connection on Route 1.
    let ping = client.request(RequestBody::Ping);
    let _ = server1.receive();
    drop(server1);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);

    // Pass 3 starts from Route 0 again; now Route 0 is healthy and answers the re-sent request.
    let mut server0 = accept(&conns0);
    server0.shake_hands(env_a());
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected {
            environment_id: env_a(),
        }
    );
    server0.answer_ping();
    assert_eq!(
        next_event(&client),
        ClientEvent::Response {
            request_id: ping,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
    assert_eq!(*attempts.lock().unwrap(), [0, 1, 0, 1, 0]);
}

#[test]
fn failover_moves_on_when_a_route_hangs_past_handshake_timeout() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let (route0, conns0) = unix_route("hung-route", 0, Arc::clone(&attempts));
    let (route1, conns1) = unix_route("good-route", 1, Arc::clone(&attempts));

    let huge_backoff = Backoff {
        initial: Duration::from_secs(30),
        max: Duration::from_secs(30),
    };
    let config =
        ClientConfig::local(build(), ClientKind::Stead).with_pinned_environment_id(env_a());
    let started = Instant::now();
    let client = Client::with_routes(
        config,
        huge_backoff,
        Some(Duration::from_millis(500)),
        vec![route0, route1],
    );

    // Route 0 accepts and never sends server_hello.
    let mut hung = accept(&conns0);

    // Client times out Route 0, closes it, and immediately fails over to Route 1.
    let mut server1 = accept(&conns1);
    server1.shake_hands(env_a());
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected {
            environment_id: env_a(),
        }
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "failover waited for backoff instead of failing over immediately"
    );
    assert_eq!(hung.try_receive(), None, "hung Route was shut down");
    assert_eq!(*attempts.lock().unwrap(), [0, 1]);
}

#[test]
fn pinned_route_mismatch_sends_no_hello_fails_over_and_is_not_retried() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let (route0, conns0) = unix_route("wrong-steady", 0, Arc::clone(&attempts));
    let (route1, conns1) = unix_route("right-steady", 1, Arc::clone(&attempts));

    let signs = Arc::new(AtomicUsize::new(0));
    let signer = CountingSigner {
        inner: Ed25519SigningKey::from_seed([0x21; Ed25519SigningKey::SEED_LEN]),
        signs: Arc::clone(&signs),
    };
    let config = ClientConfig::device(build(), ClientKind::Stead, device_a(), signer)
        .with_pinned_environment_id(env_a());
    let backoff = Backoff {
        initial: Duration::from_millis(5),
        max: Duration::from_millis(5),
    };
    let client = Client::with_routes(config, backoff, None, vec![route0, route1]);

    // Route 0 sends ServerHello for a different Environment.
    let mut wrong = accept(&conns0);
    wrong.send_server_hello(env_b(), Nonce::from_bytes([1; Nonce::LEN]));
    // Client closes without sending hello and without signing anything.
    assert_eq!(wrong.try_receive(), None);
    assert_eq!(signs.load(Ordering::Relaxed), 0);

    // Client fails over to Route 1, which reaches env_a.
    let mut right = accept(&conns1);
    let auth = right.shake_hands(env_a());
    assert!(matches!(auth, Auth::Device { device_id, .. } if device_id == device_a()));
    assert_eq!(signs.load(Ordering::Relaxed), 1);
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected {
            environment_id: env_a(),
        }
    );

    // After Route 1 drops, reconnect skips permanently rejected Route 0 and goes straight to Route 1.
    drop(right);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    let mut right_again = accept(&conns1);
    right_again.shake_hands(env_a());
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected {
            environment_id: env_a(),
        }
    );
    assert_eq!(*attempts.lock().unwrap(), [0, 1, 1]);
}

#[test]
fn all_routes_mismatched_stops_with_unreachable_and_sends_no_hello() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let (route0, conns0) = unix_route("route-b", 0, Arc::clone(&attempts));
    let (route1, conns1) = unix_route("route-c", 1, Arc::clone(&attempts));

    let config =
        ClientConfig::local(build(), ClientKind::Stead).with_pinned_environment_id(env_a());
    let backoff = Backoff {
        initial: Duration::from_millis(1),
        max: Duration::from_millis(1),
    };
    let client = Client::with_routes(config, backoff, None, vec![route0, route1]);

    let mut srv_b = accept(&conns0);
    srv_b.send_server_hello(env_b(), Nonce::from_bytes([1; Nonce::LEN]));
    assert_eq!(srv_b.try_receive(), None);

    let mut srv_c = accept(&conns1);
    srv_c.send_server_hello(env_c(), Nonce::from_bytes([2; Nonce::LEN]));
    assert_eq!(srv_c.try_receive(), None);

    let ClientEvent::Unreachable { reason } = next_event(&client) else {
        panic!("expected Unreachable");
    };
    assert!(reason.contains("route-b"), "{reason}");
    assert!(reason.contains(ENV_B), "{reason}");
    assert!(reason.contains("route-c"), "{reason}");
    assert!(reason.contains(ENV_C), "{reason}");
    assert!(reason.contains(ENV_A), "{reason}");

    assert!(
        client
            .events()
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    assert_eq!(*attempts.lock().unwrap(), [0, 1]);
}

#[test]
fn connect_environment_validates_routes_and_signer_requirements() {
    let base = ClientConfig::local(build(), ClientKind::Stead);
    let signer: Arc<dyn DeviceSigner> = Arc::new(Ed25519SigningKey::from_seed(
        [0x33; Ed25519SigningKey::SEED_LEN],
    ));

    let no_routes = Environment {
        name: "empty".to_owned(),
        environment_id: env_a(),
        device_id: None,
        notify: true,
        routes: vec![],
    };
    assert_eq!(
        Client::connect_environment(base.clone(), &no_routes, None).err(),
        Some(EnvironmentConnectError::NoRoutes)
    );

    let ws_no_device = Environment {
        name: "ws".to_owned(),
        environment_id: env_a(),
        device_id: None,
        notify: true,
        routes: vec![Route::WebSocket(WebSocketRoute::new("ws://127.0.0.1:1"))],
    };
    assert_eq!(
        Client::connect_environment(base.clone(), &ws_no_device, Some(Arc::clone(&signer))).err(),
        Some(EnvironmentConnectError::MissingDeviceId)
    );

    let ws_no_signer = Environment {
        name: "ws".to_owned(),
        environment_id: env_a(),
        device_id: Some(device_a()),
        notify: true,
        routes: vec![Route::WebSocket(WebSocketRoute::new("ws://127.0.0.1:1"))],
    };
    assert_eq!(
        Client::connect_environment(base.clone(), &ws_no_signer, None).err(),
        Some(EnvironmentConnectError::MissingDeviceSigner)
    );

    let empty_cmd = Environment {
        name: "ssh".to_owned(),
        environment_id: env_a(),
        device_id: None,
        notify: true,
        routes: vec![Route::Ssh(SshRoute::new("vps").with_remote_command("   "))],
    };
    assert!(matches!(
        Client::connect_environment(base.clone(), &empty_cmd, None),
        Err(EnvironmentConnectError::InvalidRoute(_))
    ));

    // SSH-only Environment needs neither device_id nor signer.
    let ssh_only = Environment {
        name: "ssh".to_owned(),
        environment_id: env_a(),
        device_id: None,
        notify: true,
        routes: vec![Route::Ssh(
            SshRoute::new("vps").with_program("/nonexistent-ssh"),
        )],
    };
    assert!(Client::connect_environment(base, &ssh_only, None).is_ok());
}

const FAKE_SSH: &str = r#"#!/bin/bash
here=${0%/*}
echo run >> "$here/runs"
while getopts 'To:' _; do :; done
shift $((OPTIND - 1))
shift
exec env PATH="$here/bin" /bin/bash -c "$*"
"#;

struct FakeSshHost {
    dir: PathBuf,
}

impl FakeSshHost {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "stead-env-ssh-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        let host = Self { dir };
        host.write_script("ssh", FAKE_SSH);
        host
    }

    fn write_script(&self, rel: &str, content: &str) {
        let path = self.dir.join(rel);
        fs::write(&path, content).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn install(&self, program: &str, body: &str) {
        let script = format!("#!/bin/bash\nPATH=/usr/bin:/bin\n{body}\n");
        self.write_script(&format!("bin/{program}"), &script);
    }

    fn install_bridge(&self, program: &str, args: &[&str]) -> Receiver<TcpServerEnd> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let expected_args: String = args.iter().map(|arg| format!("<{arg}>")).collect();
        self.install(
            program,
            &format!(
                r#"[[ $(printf '<%s>' "$@") == "{expected_args}" ]] || exit 2
exec 3<>/dev/tcp/127.0.0.1/{port} 4<&0
cat <&4 >&3 &
cat <&3
kill $!
exit 1"#
            ),
        );
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                if stream.set_read_timeout(Some(PATIENCE)).is_err() {
                    continue;
                }
                let server = TcpServerEnd {
                    stream,
                    decoder: length_prefixed::Decoder::new(),
                };
                if tx.send(server).is_err() {
                    return;
                }
            }
        });
        rx
    }

    fn ssh_program(&self) -> PathBuf {
        self.dir.join("ssh")
    }

    fn runs(&self) -> usize {
        fs::read_to_string(self.dir.join("runs"))
            .unwrap_or_default()
            .lines()
            .count()
    }
}

impl Drop for FakeSshHost {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct TcpServerEnd {
    stream: TcpStream,
    decoder: length_prefixed::Decoder,
}

impl TcpServerEnd {
    fn send(&mut self, frame: ControlFrame) {
        let bytes = length_prefixed::encode(&Frame::Control(frame)).unwrap();
        self.stream.write_all(&bytes).unwrap();
    }

    fn receive(&mut self) -> ControlFrame {
        let mut buf = [0; 4096];
        loop {
            match self.decoder.next_frame().unwrap() {
                Some(Frame::Control(frame)) => return frame,
                Some(frame) => panic!("not a control frame: {frame:?}"),
                None => {}
            }
            let read = self.stream.read(&mut buf).unwrap();
            assert_ne!(read, 0, "the client closed the connection");
            self.decoder.push(&buf[..read]);
        }
    }

    fn shake_hands(&mut self, environment_id: Ulid) -> Auth {
        self.send(ControlFrame::ServerHello(ServerHello {
            protocol_major: PROTOCOL_MAJOR,
            build: build(),
            environment_id,
            capabilities: Capabilities::new(),
            nonce: Nonce::from_bytes([9; Nonce::LEN]),
        }));
        let ControlFrame::Hello(hello) = self.receive() else {
            panic!("expected hello");
        };
        self.send(ControlFrame::Welcome { device_id: None });
        hello.auth
    }

    fn answer_ping(&mut self) {
        let ControlFrame::Request(request) = self.receive() else {
            panic!("expected request");
        };
        assert_eq!(request.body, RequestBody::Ping);
        self.send(ControlFrame::Response(Response {
            id: request.id,
            outcome: Outcome::Result(ResponseBody::Pong),
        }));
    }
}

struct WsServerEnd {
    socket: WebSocket<TcpStream>,
    tcp: TcpStream,
}

impl WsServerEnd {
    fn send(&mut self, frame: ControlFrame) {
        let websocket::Message::Text(json) = websocket::encode(&Frame::Control(frame)).unwrap()
        else {
            panic!("expected text frame");
        };
        self.socket.send(Message::text(json)).unwrap();
    }

    fn try_receive(&mut self) -> Option<ControlFrame> {
        match self.socket.read() {
            Ok(Message::Text(json)) => {
                match websocket::decode(websocket::Message::Text(json.to_string())).unwrap() {
                    Frame::Control(frame) => Some(frame),
                    frame => panic!("not a control frame: {frame:?}"),
                }
            }
            Ok(Message::Close(_)) | Err(_) => None,
            Ok(other) => panic!("unexpected ws message: {other:?}"),
        }
    }

    fn send_server_hello(&mut self, environment_id: Ulid, nonce: Nonce) {
        self.send(ControlFrame::ServerHello(ServerHello {
            protocol_major: PROTOCOL_MAJOR,
            build: build(),
            environment_id,
            capabilities: Capabilities::new(),
            nonce,
        }));
    }

    fn cut(self) {
        let _ = self.tcp.shutdown(Shutdown::Both);
    }
}

fn ws_listener() -> (std::net::SocketAddr, Receiver<WsServerEnd>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let _ = stream.set_read_timeout(Some(PATIENCE));
            let tcp = stream.try_clone().unwrap();
            if let Ok(socket) = tungstenite::accept(stream)
                && tx.send(WsServerEnd { socket, tcp }).is_err()
            {
                return;
            }
        }
    });
    (addr, rx)
}

#[test]
fn connect_environment_from_toml_fails_over_from_websocket_to_ssh_with_per_route_auth() {
    let (ws_addr, ws_conns) = ws_listener();
    let ssh_host = FakeSshHost::new("ws-to-ssh");
    let ssh_conns =
        ssh_host.install_bridge("docker", &["exec", "-i", "steady", "steady", "bridge"]);

    let dir = scratch_dir("ws-to-ssh-toml");
    let path = dir.join("environments.toml");
    let toml = format!(
        r#"
[environments.docker-host]
environment_id = "{ENV_A}"
device_id = "{DEVICE_A}"

[[environments.docker-host.routes]]
url = "ws://{ws_addr}"

[[environments.docker-host.routes]]
ssh = "docker-host"
remote_command = "docker exec -i steady steady bridge"
"#
    );
    fs::write(&path, toml).unwrap();

    let mut env = Environments::load(&path)
        .unwrap()
        .get("docker-host")
        .unwrap()
        .clone();
    // Swap only the `ssh` executable on the parsed SSH Route so the test uses our fake `ssh`.
    if let Route::Ssh(ssh) = &mut env.routes[1] {
        *ssh = ssh.clone().with_program(ssh_host.ssh_program());
    }

    let key = Arc::new(Ed25519SigningKey::from_seed(
        [0x77; Ed25519SigningKey::SEED_LEN],
    ));
    let backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(10),
    };
    let client = Client::connect_environment_with(
        ClientConfig::local(build(), ClientKind::Stead),
        &env,
        Some(Arc::clone(&key) as Arc<dyn DeviceSigner>),
        backoff,
        None,
    )
    .unwrap();

    // Connection 1 succeeds over WebSocket with signed Device auth.
    let mut ws1 = accept(&ws_conns);
    let nonce1 = Nonce::from_bytes([0x11; Nonce::LEN]);
    ws1.send_server_hello(env_a(), nonce1);
    let ControlFrame::Hello(hello) = ws1.try_receive().expect("ws hello") else {
        panic!("expected hello");
    };
    let Auth::Device {
        device_id,
        signature,
    } = hello.auth
    else {
        panic!("expected device auth over ws, got {:?}", hello.auth);
    };
    assert_eq!(device_id, device_a());
    assert!(key.public_key().verify(
        &device_auth_challenge(env_a(), &nonce1, device_a()),
        &signature
    ));
    ws1.send(ControlFrame::Welcome { device_id: None });
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected {
            environment_id: env_a(),
        }
    );

    // Drop WS connection; next WS attempt reaches a wrong Steady (ENV_B).
    ws1.cut();
    assert_eq!(next_event(&client), ClientEvent::Disconnected);

    let mut ws2 = accept(&ws_conns);
    ws2.send_server_hello(env_b(), Nonce::from_bytes([0x22; Nonce::LEN]));
    assert_eq!(
        ws2.try_receive(),
        None,
        "client must not send hello to a mismatched Steady"
    );

    // Client fails over to SSH Route 1 (custom remote command) using Local auth!
    let mut ssh1 = accept(&ssh_conns);
    let ssh_auth = ssh1.shake_hands(env_a());
    assert_eq!(ssh_auth, Auth::Local);
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected {
            environment_id: env_a(),
        }
    );

    let ping = client.request(RequestBody::Ping);
    ssh1.answer_ping();
    assert_eq!(
        next_event(&client),
        ClientEvent::Response {
            request_id: ping,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );

    drop(client);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn ssh_permanent_failure_fails_over_to_next_route_and_never_retries_broken_route() {
    let broken_host = FakeSshHost::new("missing-steady");
    // No `steady` installed -> ssh exits 127 (permanent failure on Route 0).

    let good_host = FakeSshHost::new("good-steady");
    let good_conns = good_host.install_bridge("steady", &["bridge"]);

    let env = Environment {
        name: "vps".to_owned(),
        environment_id: env_a(),
        device_id: None,
        notify: true,
        routes: vec![
            Route::Ssh(SshRoute::new("broken-vps").with_program(broken_host.ssh_program())),
            Route::Ssh(SshRoute::new("good-vps").with_program(good_host.ssh_program())),
        ],
    };

    let backoff = Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(10),
    };
    let client = Client::connect_environment_with(
        ClientConfig::local(build(), ClientKind::Stead),
        &env,
        None,
        backoff,
        None,
    )
    .unwrap();

    // Route 0 exits 127, so failover moves to Route 1 without stopping the client.
    let mut good1 = accept(&good_conns);
    good1.shake_hands(env_a());
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected {
            environment_id: env_a(),
        }
    );
    assert_eq!(broken_host.runs(), 1);

    // When Route 1 drops, reconnect skips permanently broken Route 0.
    drop(good1);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    let mut good2 = accept(&good_conns);
    good2.shake_hands(env_a());
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected {
            environment_id: env_a(),
        }
    );
    assert_eq!(broken_host.runs(), 1);
}

#[test]
fn stops_with_combined_unreachable_only_when_every_route_fails_permanently() {
    // Route 0: WebSocket through a proxy that always replies 407 (permanent failure).
    let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in proxy_listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = Vec::new();
            let mut byte = [0];
            while !buf.ends_with(b"\r\n\r\n") && stream.read_exact(&mut byte).is_ok() {
                buf.push(byte[0]);
            }
            let _ = stream.write_all(
                b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
            );
        }
    });

    // Route 1: SSH where bridge exits 69 (permanent failure).
    let ssh_host = FakeSshHost::new("exit-69");
    ssh_host.install("steady", "echo 'steady: database locked' >&2\nexit 69");

    let secret = "proxy-pass-never-shown";
    let env = Environment {
        name: "docker-host".to_owned(),
        environment_id: env_a(),
        device_id: Some(device_a()),
        notify: true,
        routes: vec![
            Route::WebSocket(
                WebSocketRoute::new("wss://steady.example.com")
                    .with_proxy(format!("http://me:{secret}@{proxy_addr}")),
            ),
            Route::Ssh(SshRoute::new("docker-host").with_program(ssh_host.ssh_program())),
        ],
    };

    let signer: Arc<dyn DeviceSigner> = Arc::new(Ed25519SigningKey::from_seed(
        [0x88; Ed25519SigningKey::SEED_LEN],
    ));
    let backoff = Backoff {
        initial: Duration::from_millis(5),
        max: Duration::from_millis(5),
    };
    let client = Client::connect_environment_with(
        ClientConfig::local(build(), ClientKind::Stead),
        &env,
        Some(signer),
        backoff,
        None,
    )
    .unwrap();

    let ClientEvent::Unreachable { reason } = next_event(&client) else {
        panic!("expected Unreachable once all Routes failed permanently");
    };
    assert!(reason.contains("wss://steady.example.com"), "{reason}");
    assert!(
        reason.contains("refuses the user name and password"),
        "{reason}"
    );
    assert!(reason.contains("ssh:docker-host"), "{reason}");
    assert!(
        reason.contains("no Steady could be started on docker-host"),
        "{reason}"
    );
    assert!(
        !reason.contains(secret),
        "reason leaked proxy password: {reason}"
    );
    assert!(
        client
            .events()
            .recv_timeout(Duration::from_millis(200))
            .is_err()
    );
    assert_eq!(ssh_host.runs(), 1);
}

#[test]
fn single_route_pinned_mismatch_stops_with_unreachable_and_sends_no_hello() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let (route, conns) = unix_route("only-route", 0, Arc::clone(&attempts));
    let config =
        ClientConfig::local(build(), ClientKind::Stead).with_pinned_environment_id(env_a());
    let backoff = Backoff {
        initial: Duration::from_millis(1),
        max: Duration::from_millis(1),
    };
    let client = Client::with_routes(config, backoff, None, vec![route]);

    let mut srv = accept(&conns);
    srv.send_server_hello(env_b(), Nonce::from_bytes([3; Nonce::LEN]));
    assert_eq!(srv.try_receive(), None);

    let ClientEvent::Unreachable { reason } = next_event(&client) else {
        panic!("expected Unreachable");
    };
    assert_eq!(
        reason,
        format!("only-route: reached Environment {ENV_B}, expected {ENV_A}")
    );
    assert!(
        client
            .events()
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    assert_eq!(*attempts.lock().unwrap(), [0]);
}

#[test]
fn server_rejection_on_pinned_environment_stops_without_trying_remaining_routes() {
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let (route0, conns0) = unix_route("primary", 0, Arc::clone(&attempts));
    let (route1, _conns1) = unix_route("backup", 1, Arc::clone(&attempts));

    let config =
        ClientConfig::local(build(), ClientKind::Stead).with_pinned_environment_id(env_a());
    let backoff = Backoff {
        initial: Duration::from_millis(1),
        max: Duration::from_millis(1),
    };
    let client = Client::with_routes(config, backoff, None, vec![route0, route1]);

    let mut srv0 = accept(&conns0);
    srv0.send_server_hello(env_a(), Nonce::from_bytes([4; Nonce::LEN]));
    let ControlFrame::Hello(_) = srv0.receive() else {
        panic!("expected hello");
    };
    let reason = RejectReason::BuildMismatch {
        server_build: Build {
            version: "0.2.0".to_owned(),
            git_sha: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
        },
        upgrade: Upgrade::Client,
    };
    srv0.send(ControlFrame::Rejected {
        reason: reason.clone(),
    });

    assert_eq!(next_event(&client), ClientEvent::Rejected { reason });
    assert!(
        client
            .events()
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    assert_eq!(*attempts.lock().unwrap(), [0]);
}

#[test]
fn transient_failure_keeps_retrying_even_when_other_routes_are_permanently_eliminated() {
    // Case A: Route 0 mismatches (permanent), Route 1 drops once (transient) then succeeds.
    {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let (route0, conns0) = unix_route("wrong", 0, Arc::clone(&attempts));
        let (route1, conns1) = unix_route("flaky", 1, Arc::clone(&attempts));
        let config =
            ClientConfig::local(build(), ClientKind::Stead).with_pinned_environment_id(env_a());
        let backoff = Backoff {
            initial: Duration::from_millis(5),
            max: Duration::from_millis(5),
        };
        let client = Client::with_routes(config, backoff, None, vec![route0, route1]);

        let mut wrong = accept(&conns0);
        wrong.send_server_hello(env_b(), Nonce::from_bytes([1; Nonce::LEN]));
        assert_eq!(wrong.try_receive(), None);

        // Pass 1: Route 1 drops transiently.
        drop(accept(&conns1));
        // Pass 2: Route 0 is skipped; Route 1 succeeds.
        let mut ok = accept(&conns1);
        ok.shake_hands(env_a());
        assert_eq!(
            next_event(&client),
            ClientEvent::Connected {
                environment_id: env_a(),
            }
        );
        assert_eq!(*attempts.lock().unwrap(), [0, 1, 1]);
    }

    // Case B: Route 0 drops once (transient), Route 1 mismatches (permanent), then Route 0 succeeds.
    {
        let attempts = Arc::new(Mutex::new(Vec::new()));
        let (route0, conns0) = unix_route("flaky", 0, Arc::clone(&attempts));
        let (route1, conns1) = unix_route("wrong", 1, Arc::clone(&attempts));
        let config =
            ClientConfig::local(build(), ClientKind::Stead).with_pinned_environment_id(env_a());
        let backoff = Backoff {
            initial: Duration::from_millis(5),
            max: Duration::from_millis(5),
        };
        let client = Client::with_routes(config, backoff, None, vec![route0, route1]);

        // Pass 1: Route 0 drops transiently, Route 1 mismatches permanently.
        drop(accept(&conns0));
        let mut wrong = accept(&conns1);
        wrong.send_server_hello(env_b(), Nonce::from_bytes([2; Nonce::LEN]));
        assert_eq!(wrong.try_receive(), None);

        // Pass 2: Route 0 succeeds; Route 1 is never retried.
        let mut ok = accept(&conns0);
        ok.shake_hands(env_a());
        assert_eq!(
            next_event(&client),
            ClientEvent::Connected {
                environment_id: env_a(),
            }
        );
        assert_eq!(*attempts.lock().unwrap(), [0, 1, 0]);
    }
}
