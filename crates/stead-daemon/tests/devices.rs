//! Seam 1 tests for paired Devices and single-use pairing codes against a real in-process Steady
//! driven through `stead-client`: pairing, persistence, auth and revocation disconnect, 1-minute
//! last-seen / last-Route throttling, `pair_mint` host resolution, and hashed-only code storage.

mod common;

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use common::{Home, PATIENCE, build, next_event, outcome, wait_for};
use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Ed25519SigningKey, WebSocketRoute};
use stead_daemon::database::{Database, MIGRATIONS, devices as db_devices};
use stead_daemon::serve::RunningSteady;
use stead_daemon::settings::sections::NotificationKind;
use stead_protocol::codec::{Frame, websocket};
use stead_protocol::handshake::{
    Auth, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR, PairAuth, RejectReason,
    device_auth_challenge, pair_auth_challenge,
};
use stead_protocol::pairing::{
    Device, DeviceName, DeviceRole, OutstandingPairingCode, PAIRING_CODE_LIFETIME, PairingCode,
    PairingCodeRef, PairingLink,
};
use stead_protocol::request::{ErrorCode, Outcome, Request, RequestBody, Response, ResponseBody};
use stead_protocol::{CloseReason, ControlFrame, Nonce, Timestamp, Ulid, UuidV7};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket};

const ANY_PORT: &str = "listen = \"127.0.0.1:0\"\n";

fn web_address(steady: &RunningSteady) -> SocketAddr {
    wait_for("the network listener", || steady.web_address())
}

fn fast_backoff() -> Backoff {
    Backoff {
        initial: Duration::from_millis(10),
        max: Duration::from_millis(50),
    }
}

/// Mints a pairing code through `client` and returns `(code_id, code, expires_at, environment_id, link)`.
fn mint(client: &Client) -> (Ulid, PairingCode, Timestamp, Ulid, Option<Box<PairingLink>>) {
    let request = client.request(RequestBody::PairMint);
    match outcome(client, request) {
        Outcome::Result(ResponseBody::PairMinted {
            code_id,
            code,
            expires_at,
            environment_id,
            link,
        }) => (code_id, code, expires_at, environment_id, link),
        other => panic!("expected PairMinted, got {other:?}"),
    }
}

fn list_devices(client: &Client) -> (Vec<Device>, Vec<OutstandingPairingCode>) {
    let request = client.request(RequestBody::DevicesList);
    match outcome(client, request) {
        Outcome::Result(ResponseBody::DevicesList {
            devices,
            pairing_codes,
        }) => (devices, pairing_codes),
        other => panic!("expected DevicesList, got {other:?}"),
    }
}

fn connect_pair_ws(
    address: SocketAddr,
    environment_id: Ulid,
    kind: ClientKind,
    code: PairingCode,
    name: &str,
    key: Ed25519SigningKey,
) -> Client {
    let route = WebSocketRoute::new(format!("ws://{address}"));
    let config = ClientConfig::pair(build(), kind, code, name.parse().unwrap(), key)
        .with_pinned_environment_id(environment_id);
    Client::with_dialer(config, fast_backoff(), move || Ok(route.connect()))
}

fn connect_device_ws(
    address: SocketAddr,
    environment_id: Ulid,
    kind: ClientKind,
    device_id: Ulid,
    key: Ed25519SigningKey,
) -> Client {
    let route = WebSocketRoute::new(format!("ws://{address}"));
    let config = ClientConfig::device(build(), kind, device_id, key)
        .with_pinned_environment_id(environment_id);
    Client::with_dialer(config, fast_backoff(), move || Ok(route.connect()))
}

/// Pairs a new Device over `/ws` and waits for both `Paired` and `Connected`.
fn pair_over_ws(
    address: SocketAddr,
    environment_id: Ulid,
    kind: ClientKind,
    code: PairingCode,
    name: &str,
    key: Ed25519SigningKey,
) -> (Client, Ulid) {
    let client = connect_pair_ws(address, environment_id, kind, code, name, key);
    let ClientEvent::Paired { device_id } = next_event(&client) else {
        panic!("expected ClientEvent::Paired");
    };
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected { environment_id }
    );
    (client, device_id)
}

/// A raw WebSocket client that lets tests set an explicit HTTP `Host` header (as a fronting proxy
/// would) and drive individual handshake or request frames directly.
struct RawWs {
    socket: WebSocket<TcpStream>,
    next_id: u64,
}

impl RawWs {
    fn connect(address: SocketAddr, host: Option<&str>) -> (Self, Ulid, Nonce) {
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut request = format!("ws://{address}/ws").into_client_request().unwrap();
        if let Some(host) = host {
            request.headers_mut().insert("host", host.parse().unwrap());
        }
        let (socket, _) = tungstenite::client(request, stream).unwrap();
        let mut ws = Self { socket, next_id: 1 };
        let ControlFrame::ServerHello(hello) = ws.receive() else {
            panic!("expected server_hello");
        };
        (ws, hello.environment_id, hello.nonce)
    }

    fn send(&mut self, frame: ControlFrame) {
        let websocket::Message::Text(json) = websocket::encode(&Frame::Control(frame)).unwrap()
        else {
            panic!("control frame encodes as text");
        };
        self.socket.send(Message::text(json)).unwrap();
    }

    fn receive(&mut self) -> ControlFrame {
        let Message::Text(json) = self.socket.read().unwrap() else {
            panic!("expected text WebSocket frame");
        };
        match websocket::decode(websocket::Message::Text(json.to_string())).unwrap() {
            Frame::Control(frame) => frame,
            frame => panic!("expected control frame, got {frame:?}"),
        }
    }

    fn pair(
        &mut self,
        environment_id: Ulid,
        nonce: &Nonce,
        kind: ClientKind,
        code: PairingCode,
        name: &str,
        key: &Ed25519SigningKey,
    ) -> ControlFrame {
        let device_name: DeviceName = name.parse().unwrap();
        let public_key = key.public_key();
        let challenge =
            pair_auth_challenge(environment_id, nonce, &code, &public_key, &device_name);
        let signature = key.sign(&challenge);
        self.send(ControlFrame::Hello(Hello {
            protocol_major: PROTOCOL_MAJOR,
            build: build(),
            capabilities: Capabilities::new(),
            client_kind: kind,
            auth: Auth::Pair(Box::new(PairAuth {
                code,
                public_key,
                device_name,
                signature,
            })),
        }));
        self.receive()
    }

    fn auth_device(
        &mut self,
        environment_id: Ulid,
        nonce: &Nonce,
        kind: ClientKind,
        device_id: Ulid,
        key: &Ed25519SigningKey,
    ) -> ControlFrame {
        let challenge = device_auth_challenge(environment_id, nonce, device_id);
        self.send(ControlFrame::Hello(Hello {
            protocol_major: PROTOCOL_MAJOR,
            build: build(),
            capabilities: Capabilities::new(),
            client_kind: kind,
            auth: Auth::Device {
                device_id,
                signature: key.sign(&challenge),
            },
        }));
        self.receive()
    }

    fn request(&mut self, body: RequestBody, client_request_id: Option<UuidV7>) -> Outcome {
        let id = self.next_id;
        self.next_id += 1;
        self.send(ControlFrame::Request(Request {
            id,
            client_request_id,
            body,
        }));
        let ControlFrame::Response(Response { id: reply, outcome }) = self.receive() else {
            panic!("expected response");
        };
        assert_eq!(reply, id);
        outcome
    }
}

fn uuid_v7(tail: u16) -> UuidV7 {
    format!("017f22e2-79b0-7cc3-98c4-dc0c0c07{tail:04x}")
        .parse()
        .unwrap()
}

#[test]
fn pair_mint_host_resolution_and_local_first_device_pairing() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = web_address(&steady);
    let (local, env_id) = home.connect();

    // Fresh Steady with no listen.public_url: local socket mints a code with no link, still
    // carrying the code and Environment id so the first Device can pair.
    let t0 = home.now();
    let (code_id, code, expires_at, minted_env, link) = mint(&local);
    assert_eq!(minted_env, env_id);
    assert_eq!(
        expires_at.unix_millis(),
        t0.unix_millis() + PAIRING_CODE_LIFETIME.as_millis() as i64
    );
    assert_eq!(link, None);

    let (devices, codes) = list_devices(&local);
    assert!(devices.is_empty());
    assert_eq!(
        codes,
        [OutstandingPairingCode {
            id: code_id,
            minted_at: t0,
            expires_at,
        }]
    );

    // Pair the first Device over `/ws` with the locally minted code.
    let key = Ed25519SigningKey::from_seed([0x11; 32]);
    let (device_client, device_id) = pair_over_ws(
        address,
        env_id,
        ClientKind::Stead,
        code,
        "work-mac",
        key.clone(),
    );

    let (devices, codes) = list_devices(&local);
    assert!(codes.is_empty());
    assert_eq!(
        devices,
        [Device {
            id: device_id,
            name: "work-mac".parse().unwrap(),
            client_kind: ClientKind::Stead,
            role: DeviceRole::Full,
            paired_at: t0,
            last_seen_at: Some(t0),
            last_route: Some(address.to_string()),
            push_enabled: false,
        }]
    );

    // Minting over `/ws` without listen.public_url uses the `/ws` request Host (including its
    // non-default ephemeral port).
    let (_, ws_code, _, _, ws_link) = mint(&device_client);
    assert_eq!(
        ws_link.as_deref().map(ToString::to_string),
        Some(format!(
            "https://{address}/pair#env={env_id}&code={ws_code}"
        ))
    );

    // Explicit `/ws` Host headers: non-default port kept, default port 443 omitted.
    let (mut custom_ws, ws_env, nonce) = RawWs::connect(address, Some("steady.example.com:8443"));
    assert_eq!(
        custom_ws.auth_device(ws_env, &nonce, ClientKind::Stead, device_id, &key),
        ControlFrame::Welcome { device_id: None }
    );
    let Outcome::Result(ResponseBody::PairMinted {
        code: host_code,
        link: host_link,
        ..
    }) = custom_ws.request(RequestBody::PairMint, Some(uuid_v7(1)))
    else {
        panic!("expected PairMinted");
    };
    assert_eq!(
        host_link.as_deref().map(ToString::to_string),
        Some(format!(
            "https://steady.example.com:8443/pair#env={env_id}&code={host_code}"
        ))
    );

    let (mut port443_ws, ws_env, nonce) = RawWs::connect(address, Some("steady.example.com:443"));
    assert_eq!(
        port443_ws.auth_device(ws_env, &nonce, ClientKind::Stead, device_id, &key),
        ControlFrame::Welcome { device_id: None }
    );
    let Outcome::Result(ResponseBody::PairMinted {
        code: default_port_code,
        link: default_port_link,
        ..
    }) = port443_ws.request(RequestBody::PairMint, Some(uuid_v7(2)))
    else {
        panic!("expected PairMinted");
    };
    assert_eq!(
        default_port_link.as_deref().map(ToString::to_string),
        Some(format!(
            "https://steady.example.com/pair#env={env_id}&code={default_port_code}"
        ))
    );

    // Setting listen.public_url overrides `/ws` Host and supplies the link on the local socket too.
    home.configure(&format!(
        "[listen]\naddress = \"{address}\"\npublic_url = \"https://public.example.com:9443/\"\n"
    ));
    let expected_prefix = format!("https://public.example.com:9443/pair#env={env_id}&code=");
    wait_for("listen.public_url to reload", || {
        let (_, _, _, _, link) = mint(&local);
        link.filter(|link| link.to_string().starts_with(&expected_prefix))
    });
    let (_, _, _, _, ws_overridden_link) = mint(&device_client);
    assert!(
        ws_overridden_link
            .as_deref()
            .is_some_and(|link| link.to_string().starts_with(&expected_prefix)),
        "listen.public_url must take precedence over /ws Host: {ws_overridden_link:?}"
    );

    // listen.public_url with explicit :443 omits the default port in the pairing link.
    home.configure(&format!(
        "[listen]\naddress = \"{address}\"\npublic_url = \"https://public.example.com:443\"\n"
    ));
    let default_prefix = format!("https://public.example.com/pair#env={env_id}&code=");
    wait_for("listen.public_url with :443 to reload", || {
        let (_, _, _, _, link) = mint(&local);
        link.filter(|link| link.to_string().starts_with(&default_prefix))
    });
}

#[test]
fn paired_devices_and_codes_persist_across_restart_and_validate_keys() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = web_address(&steady);
    let (local, env_id) = home.connect();

    let (_, code_before_restart, _, _, _) = mint(&local);
    let (_, code_for_later, _, _, _) = mint(&local);
    let key = Ed25519SigningKey::from_seed([0x22; 32]);
    let (paired, device_id) = pair_over_ws(
        address,
        env_id,
        ClientKind::Web,
        code_before_restart.clone(),
        "iPhone · Safari",
        key.clone(),
    );
    // Code is single-use.
    let reuse = connect_pair_ws(
        address,
        env_id,
        ClientKind::Web,
        code_before_restart,
        "other",
        Ed25519SigningKey::from_seed([0x33; 32]),
    );
    assert_eq!(
        next_event(&reuse),
        ClientEvent::Rejected {
            reason: RejectReason::PairingCodeInvalid,
        }
    );
    drop(paired);
    drop(local);
    drop(steady);

    // Restart Steady on the same SQLite database.
    let steady = home.start(home.options());
    let address = web_address(&steady);

    // Existing paired Device authenticates after restart.
    let reconnected = connect_device_ws(address, env_id, ClientKind::Web, device_id, key);
    assert_eq!(
        next_event(&reconnected),
        ClientEvent::Connected {
            environment_id: env_id
        }
    );
    let ping = reconnected.request(RequestBody::Ping);
    assert_eq!(
        outcome(&reconnected, ping),
        Outcome::Result(ResponseBody::Pong)
    );

    // Wrong key for a known Device id is rejected with AuthFailed.
    let wrong_key = connect_device_ws(
        address,
        env_id,
        ClientKind::Web,
        device_id,
        Ed25519SigningKey::from_seed([0x44; 32]),
    );
    assert_eq!(
        next_event(&wrong_key),
        ClientEvent::Rejected {
            reason: RejectReason::AuthFailed,
        }
    );

    // Unknown Device id is rejected with AuthFailed.
    let unknown_id = Ulid::from_u128(999);
    let unknown_device = connect_device_ws(
        address,
        env_id,
        ClientKind::Stead,
        unknown_id,
        Ed25519SigningKey::from_seed([0x55; 32]),
    );
    assert_eq!(
        next_event(&unknown_device),
        ClientEvent::Rejected {
            reason: RejectReason::AuthFailed,
        }
    );

    // Outstanding pairing code minted before restart still works after restart.
    let (_, second_id) = pair_over_ws(
        address,
        env_id,
        ClientKind::Stead,
        code_for_later,
        "laptop",
        Ed25519SigningKey::from_seed([0x66; 32]),
    );
    let (devices, codes) = list_devices(&reconnected);
    assert!(codes.is_empty());
    let ids: Vec<Ulid> = devices.iter().map(|device| device.id).collect();
    assert_eq!(ids, [device_id, second_id]);
}

#[test]
fn pairing_code_expiry_wrong_attempts_and_revocation() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = web_address(&steady);
    let (local, env_id) = home.connect();

    // 1. Code invalidated after 5 wrong attempts; unknown code guesses don't affect other codes.
    let (code_b_id, code_b, _, _, _) = mint(&local);
    let (_, code_c, _, _, _) = mint(&local);

    // Unknown code guesses never affect code_b or code_c.
    for guess in 0..8u8 {
        let fake = PairingCode::from_bytes([0, 0, 0, 0, guess]);
        if fake == code_b || fake == code_c {
            continue;
        }
        let client = connect_pair_ws(
            address,
            env_id,
            ClientKind::Stead,
            fake,
            "guesser",
            Ed25519SigningKey::from_seed([0x10; 32]),
        );
        assert_eq!(
            next_event(&client),
            ClientEvent::Rejected {
                reason: RejectReason::PairingCodeInvalid,
            }
        );
    }

    let attacker_key = Ed25519SigningKey::from_seed([0xaa; 32]);
    for attempt in 0..5 {
        let (mut ws, ws_env, _nonce) = RawWs::connect(address, None);
        // Sign over a wrong nonce so the signature check fails against code_b.
        let wrong_nonce = Nonce::from_bytes([0xee; Nonce::LEN]);
        let reply = ws.pair(
            ws_env,
            &wrong_nonce,
            ClientKind::Stead,
            code_b.clone(),
            "bad",
            &attacker_key,
        );
        assert_eq!(
            reply,
            ControlFrame::Rejected {
                reason: RejectReason::AuthFailed,
            },
            "attempt {attempt}"
        );
    }
    // After 5 wrong attempts, code_b is invalidated even with a valid signature, and unlisted.
    let (_, codes) = list_devices(&local);
    assert!(!codes.iter().any(|code| code.id == code_b_id));
    let client = connect_pair_ws(
        address,
        env_id,
        ClientKind::Stead,
        code_b,
        "late-valid",
        attacker_key.clone(),
    );
    assert_eq!(
        next_event(&client),
        ClientEvent::Rejected {
            reason: RejectReason::PairingCodeInvalid,
        }
    );
    // code_c was unaffected.
    let _ = pair_over_ws(
        address,
        env_id,
        ClientKind::Stead,
        code_c,
        "valid",
        attacker_key,
    );

    // 2. Revoking by id and by code, and refusing non-outstanding codes.
    let (id_d, code_d, _, _, _) = mint(&local);
    let (_, code_e, _, _, _) = mint(&local);

    let req = local.request(RequestBody::PairCodeRevoke {
        pairing_code: PairingCodeRef::Id { id: id_d },
    });
    assert_eq!(
        outcome(&local, req),
        Outcome::Result(ResponseBody::PairCodeRevoked)
    );
    let req = local.request(RequestBody::PairCodeRevoke {
        pairing_code: PairingCodeRef::Code {
            code: code_e.clone(),
        },
    });
    assert_eq!(
        outcome(&local, req),
        Outcome::Result(ResponseBody::PairCodeRevoked)
    );
    let repeat_different_id = local.request(RequestBody::PairCodeRevoke {
        pairing_code: PairingCodeRef::Code {
            code: code_e.clone(),
        },
    });
    assert!(matches!(
        outcome(&local, repeat_different_id),
        Outcome::Error(error) if error.code == ErrorCode::UnknownPairingCode
    ));
    for revoked in [code_d, code_e] {
        let client = connect_pair_ws(
            address,
            env_id,
            ClientKind::Stead,
            revoked,
            "after-revoke",
            Ed25519SigningKey::from_seed([0xbb; 32]),
        );
        assert_eq!(
            next_event(&client),
            ClientEvent::Rejected {
                reason: RejectReason::PairingCodeInvalid,
            }
        );
    }

    // 3. Expiry at PAIRING_CODE_LIFETIME (5 minutes).
    let (id_exp, code_exp, _, _, _) = mint(&local);
    home.advance_clock(PAIRING_CODE_LIFETIME);
    let (_, codes) = list_devices(&local);
    assert!(codes.is_empty());
    let revoke_expired = local.request(RequestBody::PairCodeRevoke {
        pairing_code: PairingCodeRef::Id { id: id_exp },
    });
    assert!(matches!(
        outcome(&local, revoke_expired),
        Outcome::Error(error) if error.code == ErrorCode::UnknownPairingCode
    ));
    let expired_client = connect_pair_ws(
        address,
        env_id,
        ClientKind::Stead,
        code_exp,
        "expired",
        Ed25519SigningKey::from_seed([0xcc; 32]),
    );
    assert_eq!(
        next_event(&expired_client),
        ClientEvent::Rejected {
            reason: RejectReason::PairingCodeInvalid,
        }
    );
}

#[test]
fn revoking_device_deletes_push_subscription_revokes_minted_codes_and_drops_sessions() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = web_address(&steady);
    let (local, env_id) = home.connect();

    // Pair Device 1 and Device 2.
    let (_, c1, _, _, _) = mint(&local);
    let (_, c2, _, _, _) = mint(&local);
    let key1 = Ed25519SigningKey::from_seed([0x31; 32]);
    let key2 = Ed25519SigningKey::from_seed([0x32; 32]);
    let (d1_conn_a, d1_id) =
        pair_over_ws(address, env_id, ClientKind::Web, c1, "phone", key1.clone());
    let (d2_conn, d2_id) = pair_over_ws(address, env_id, ClientKind::Stead, c2, "mac", key2);

    // Open a second active `/ws` connection for Device 1.
    let d1_conn_b = connect_device_ws(address, env_id, ClientKind::Web, d1_id, key1);
    assert_eq!(
        next_event(&d1_conn_b),
        ClientEvent::Connected {
            environment_id: env_id
        }
    );

    // Store a Web Push subscription and per-kind switches on Device 1 (as #140 piece 7 will).
    let subscription = db_devices::PushSubscription {
        endpoint: "https://push.example.com/sub/abc".to_owned(),
        p256dh: "p256dh-key".to_owned(),
        auth: "auth-secret".to_owned(),
        origin: Some("https://steady.example.com".to_owned()),
        kinds: Some(BTreeMap::from([
            (NotificationKind::NeedsYou, true),
            (NotificationKind::TurnFinished, false),
        ])),
        last_error: Some("transient 502".to_owned()),
    };
    let stored = steady
        .database()
        .write({
            let subscription = subscription.clone();
            move |tx| db_devices::set_push_subscription(tx, d1_id, &subscription)
        })
        .unwrap();
    assert!(stored);

    // Device 1 mints a pairing code before being revoked.
    let (d1_code_id, d1_code, _, _, _) = mint(&d1_conn_a);

    // devices_list reports push_enabled per Device and the outstanding code.
    let (devices, codes) = list_devices(&local);
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0].id, d1_id);
    assert!(devices[0].push_enabled);
    assert_eq!(devices[1].id, d2_id);
    assert!(!devices[1].push_enabled);
    assert_eq!(codes.len(), 1);
    assert_eq!(codes[0].id, d1_code_id);

    // Revoke Device 1 from the local client.
    let revoke = local.request(RequestBody::DeviceRevoke { device_id: d1_id });
    assert_eq!(
        outcome(&local, revoke),
        Outcome::Result(ResponseBody::DeviceRevoked)
    );

    // Both active sessions of Device 1 immediately close with DeviceRevoked, and reconnecting is
    // rejected with RejectReason::DeviceRevoked.
    for conn in [&d1_conn_a, &d1_conn_b] {
        assert_eq!(
            next_event(conn),
            ClientEvent::Closed {
                reason: CloseReason::DeviceRevoked,
            }
        );
        assert_eq!(next_event(conn), ClientEvent::Disconnected);
        assert_eq!(
            next_event(conn),
            ClientEvent::Rejected {
                reason: RejectReason::DeviceRevoked,
            }
        );
    }

    // Device 2's connection stays alive.
    let ping = d2_conn.request(RequestBody::Ping);
    assert_eq!(outcome(&d2_conn, ping), Outcome::Result(ResponseBody::Pong));

    // Device 1 and the code it minted are gone from devices_list.
    let (devices, codes) = list_devices(&local);
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id, d2_id);
    assert!(codes.is_empty());

    // The code minted by Device 1 can no longer pair a new Device.
    let late_pair = connect_pair_ws(
        address,
        env_id,
        ClientKind::Stead,
        d1_code,
        "intruder",
        Ed25519SigningKey::from_seed([0x99; 32]),
    );
    assert_eq!(
        next_event(&late_pair),
        ClientEvent::Rejected {
            reason: RejectReason::PairingCodeInvalid,
        }
    );

    // Device 1's stored push subscription was deleted on revocation.
    let push_after = steady
        .database()
        .read(|conn| db_devices::push_subscription(conn, d1_id))
        .unwrap();
    assert_eq!(push_after, None);

    // Revoking Device 1 again is idempotent; revoking an unknown Device returns UnknownDevice.
    let revoke_again = local.request(RequestBody::DeviceRevoke { device_id: d1_id });
    assert_eq!(
        outcome(&local, revoke_again),
        Outcome::Result(ResponseBody::DeviceRevoked)
    );
    let revoke_unknown = local.request(RequestBody::DeviceRevoke {
        device_id: Ulid::from_u128(12345),
    });
    assert!(matches!(
        outcome(&local, revoke_unknown),
        Outcome::Error(error) if error.code == ErrorCode::UnknownDevice
    ));
}

#[test]
fn device_revoking_itself_gets_the_answer_and_then_closes() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = web_address(&steady);
    let (local, env_id) = home.connect();

    let (_, code, _, _, _) = mint(&local);
    let key = Ed25519SigningKey::from_seed([0x41; 32]);
    let (device, device_id) = pair_over_ws(address, env_id, ClientKind::Stead, code, "self", key);

    let revoke = device.request(RequestBody::DeviceRevoke { device_id });
    assert_eq!(
        next_event(&device),
        ClientEvent::Response {
            request_id: revoke,
            outcome: Outcome::Result(ResponseBody::DeviceRevoked),
        }
    );
    assert_eq!(
        next_event(&device),
        ClientEvent::Closed {
            reason: CloseReason::DeviceRevoked,
        }
    );
    assert_eq!(next_event(&device), ClientEvent::Disconnected);
    assert_eq!(
        next_event(&device),
        ClientEvent::Rejected {
            reason: RejectReason::DeviceRevoked,
        }
    );
}

#[test]
fn last_seen_and_last_route_are_throttled_to_once_per_minute() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let steady = home.start(home.options());
    let address = web_address(&steady);
    let (local, _) = home.connect();
    let t0 = home.now();

    let (_, code, _, _, _) = mint(&local);
    let key = Ed25519SigningKey::from_seed([0x51; 32]);
    let (mut ws1, ws_env, nonce) = RawWs::connect(address, Some("route-one.example.com:8443"));
    let ControlFrame::Welcome {
        device_id: Some(device_id),
    } = ws1.pair(ws_env, &nonce, ClientKind::Stead, code, "throttled", &key)
    else {
        panic!("expected welcome with device_id");
    };

    let seen_and_route = |client: &Client| -> (Option<Timestamp>, Option<String>) {
        let (devices, _) = list_devices(client);
        assert_eq!(devices.len(), 1);
        (devices[0].last_seen_at, devices[0].last_route.clone())
    };
    assert_eq!(
        seen_and_route(&local),
        (Some(t0), Some("route-one.example.com:8443".to_owned()))
    );

    // 30 seconds later (< 1 minute): reconnecting over a new Route and sending requests must NOT
    // overwrite last_seen_at or last_route.
    home.advance_clock(Duration::from_secs(30));
    let (mut ws2, ws_env, nonce) = RawWs::connect(address, Some("route-two.example.com:9443"));
    assert_eq!(
        ws2.auth_device(ws_env, &nonce, ClientKind::Stead, device_id, &key),
        ControlFrame::Welcome { device_id: None }
    );
    assert_eq!(
        ws2.request(RequestBody::Ping, None),
        Outcome::Result(ResponseBody::Pong)
    );
    assert_eq!(
        seen_and_route(&local),
        (Some(t0), Some("route-one.example.com:8443".to_owned()))
    );

    // At 59 seconds (< 1 minute): still throttled.
    home.advance_clock(Duration::from_secs(29));
    assert_eq!(
        ws2.request(RequestBody::Ping, None),
        Outcome::Result(ResponseBody::Pong)
    );
    assert_eq!(
        seen_and_route(&local),
        (Some(t0), Some("route-one.example.com:8443".to_owned()))
    );

    // At exactly 60 seconds: updates both last_seen_at and last_route.
    home.advance_clock(Duration::from_secs(1));
    let t60 = home.now();
    assert_eq!(
        ws2.request(RequestBody::Ping, None),
        Outcome::Result(ResponseBody::Pong)
    );
    assert_eq!(
        seen_and_route(&local),
        (Some(t60), Some("route-two.example.com:9443".to_owned()))
    );

    // Throttle also survives a Steady restart (checked against SQLite's last_seen_at).
    drop(ws1);
    drop(ws2);
    drop(local);
    drop(steady);

    home.advance_clock(Duration::from_secs(30));
    let steady = home.start(home.options());
    let address = web_address(&steady);
    let (local, _) = home.connect();

    let (mut ws3, ws_env, nonce) = RawWs::connect(address, Some("route-three.example.com:7443"));
    assert_eq!(
        ws3.auth_device(ws_env, &nonce, ClientKind::Stead, device_id, &key),
        ControlFrame::Welcome { device_id: None }
    );
    assert_eq!(
        seen_and_route(&local),
        (Some(t60), Some("route-two.example.com:9443".to_owned()))
    );

    // 30 seconds more (60 seconds since t60): updates to t120 and route-three.
    home.advance_clock(Duration::from_secs(30));
    let t120 = home.now();
    assert_eq!(
        ws3.request(RequestBody::Ping, None),
        Outcome::Result(ResponseBody::Pong)
    );
    assert_eq!(
        seen_and_route(&local),
        (Some(t120), Some("route-three.example.com:7443".to_owned()))
    );
}

#[test]
fn pair_mint_dedupes_in_memory_and_never_stores_plaintext_codes_in_sqlite() {
    let home = Home::new();
    home.configure(
        "[listen]\naddress = \"127.0.0.1:0\"\npublic_url = \"https://steady.example.com:8443\"\n",
    );
    let steady = home.start(home.options());
    let (local, _) = home.connect();

    let client_request_id = uuid_v7(0x42);
    let first =
        local.request_with_client_request_id(RequestBody::PairMint, Some(client_request_id));
    let first_outcome = outcome(&local, first);
    let Outcome::Result(ResponseBody::PairMinted {
        code_id, ref code, ..
    }) = first_outcome
    else {
        panic!("expected PairMinted, got {first_outcome:?}");
    };

    // Re-sending with the same client_request_id returns the exact same PairMinted outcome and
    // mints no second code.
    let second =
        local.request_with_client_request_id(RequestBody::PairMint, Some(client_request_id));
    assert_eq!(outcome(&local, second), first_outcome);
    let (_, codes) = list_devices(&local);
    assert_eq!(codes.len(), 1);
    assert_eq!(codes[0].id, code_id);

    // Neither pairing_codes nor dedupe in SQLite stores the plaintext code.
    let plaintext = code.as_str().to_owned();
    let leaked: bool = steady
        .database()
        .read(|conn| {
            let in_codes: i64 = conn.query_row(
                "SELECT count(*) FROM pairing_codes WHERE code_hash = ?1 OR id = ?1",
                [&plaintext],
                |row| row.get(0),
            )?;
            let in_dedupe: i64 = conn.query_row(
                "SELECT count(*) FROM dedupe WHERE instr(outcome, ?1) > 0",
                [&plaintext],
                |row| row.get(0),
            )?;
            Ok(in_codes > 0 || in_dedupe > 0)
        })
        .unwrap();
    assert!(
        !leaked,
        "plaintext pairing code must never be written to SQLite"
    );

    // Re-sending after the 5-minute code expiry (still within the 24-hour dedupe window) returns
    // the recorded response instead of minting a fresh live code; past 24 hours it mints anew.
    home.advance_clock(Duration::from_secs(10 * 60));
    let within_window =
        local.request_with_client_request_id(RequestBody::PairMint, Some(client_request_id));
    assert_eq!(outcome(&local, within_window), first_outcome);
    assert!(list_devices(&local).1.is_empty());

    home.advance_clock(Duration::from_secs(24 * 60 * 60));
    let after_window =
        local.request_with_client_request_id(RequestBody::PairMint, Some(client_request_id));
    let Outcome::Result(ResponseBody::PairMinted {
        code_id: newer_id, ..
    }) = outcome(&local, after_window)
    else {
        panic!("expected fresh PairMinted after dedupe window");
    };
    assert_ne!(newer_id, code_id);
}

#[test]
fn upgrading_from_schema_32_adds_device_and_pairing_tables() {
    let home = Home::new();
    home.configure(ANY_PORT);
    let paths = home.paths();
    paths.prepare().unwrap();
    {
        let _old = Database::open(
            &paths.database(),
            &paths.progress_note(),
            &MIGRATIONS[..32],
            home.now(),
            |_| (),
        )
        .unwrap();
    }

    let steady = home.start(home.options());
    let address = web_address(&steady);
    let (local, env_id) = home.connect();
    let (_, code, _, _, _) = mint(&local);
    let key = Ed25519SigningKey::from_seed([0x88; 32]);
    let (_, device_id) = pair_over_ws(address, env_id, ClientKind::Stead, code, "upgraded", key);
    let (devices, codes) = list_devices(&local);
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].id, device_id);
    assert!(codes.is_empty());
}
