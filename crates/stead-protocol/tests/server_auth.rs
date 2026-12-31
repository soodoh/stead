//! Device authentication edge cases against `ServerSession` that the conformance fixtures don't
//! cover: unknown Devices, a bad signature for a revoked Device (which must not leak revocation),
//! binding to Environment id and Device id, `Principal::Device` propagation, and a second `hello`
//! on the same connection.

mod common;

use common::{Steady, drain, send};
use stead_protocol::codec::Frame;
use stead_protocol::handshake::{
    Auth, Build, Capabilities, ClientKind, Ed25519SigningKey, Hello, PROTOCOL_MAJOR, RejectReason,
};
use stead_protocol::request::{Request, RequestBody};
use stead_protocol::server::{
    DEFAULT_OUTBOUND_QUEUE_BYTES, DEFAULT_SNAPSHOT_CHUNK_BYTES, Listener, Output, Principal,
    RegisteredDevice, ServerConfig, ServerSession,
};
use stead_protocol::{CloseReason, ControlFrame, Nonce, Timestamp, Ulid, UuidV7};

const ENV_A: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const ENV_B: &str = "01KCRT0000ENVB000000000002";
const DEVICE_A: &str = "01KCRT0000DEVC000000000001";
const DEVICE_B: &str = "01KCRT0000DEVC000000000002";

fn build() -> Build {
    Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    }
}

fn key_a() -> Ed25519SigningKey {
    Ed25519SigningKey::from_seed([0x11; Ed25519SigningKey::SEED_LEN])
}

fn key_b() -> Ed25519SigningKey {
    Ed25519SigningKey::from_seed([0x22; Ed25519SigningKey::SEED_LEN])
}

fn session_for(
    steady: Steady,
    environment_id: Ulid,
    listener: Listener,
    nonce: Nonce,
) -> ServerSession<Steady> {
    let config = ServerConfig {
        environment_id,
        build: build(),
        capabilities: Capabilities::new(),
        listener,
        snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
        outbound_queue_bytes: DEFAULT_OUTBOUND_QUEUE_BYTES,
    };
    let mut session = ServerSession::new(config, nonce, steady);
    // Drop the initial `server_hello` so assertions see the response to `hello`.
    drain(&mut session);
    session
}

fn device_hello(
    device_id: Ulid,
    key: &Ed25519SigningKey,
    env: Ulid,
    nonce: &Nonce,
) -> ControlFrame {
    ControlFrame::Hello(Hello {
        protocol_major: PROTOCOL_MAJOR,
        build: build(),
        capabilities: Capabilities::new(),
        client_kind: ClientKind::Stead,
        auth: Auth::Device {
            device_id,
            signature: key.sign_device_auth(env, nonce, device_id),
        },
    })
}

#[test]
fn valid_device_auth_opens_as_device_principal() {
    let env: Ulid = ENV_A.parse().unwrap();
    let device: Ulid = DEVICE_A.parse().unwrap();
    let nonce = Nonce::from_bytes([0x42; Nonce::LEN]);
    let key = key_a();

    let steady = Steady::default();
    steady.devices.borrow_mut().insert(
        device,
        RegisteredDevice {
            public_key: key.public_key(),
            revoked: false,
        },
    );

    let mut session = session_for(steady.clone(), env, Listener::WebSocket, nonce);
    let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
    session.handle_frame(Frame::Control(device_hello(device, &key, env, &nonce)), now);

    assert!(session.is_open());
    assert_eq!(
        drain(&mut session),
        [Output::Send(Frame::Control(ControlFrame::Welcome {
            device_id: None
        }))]
    );

    // A mutating request is scoped under Principal::Device(device).
    let client_request_id: UuidV7 = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap();
    session.handle_frame(
        Frame::Control(ControlFrame::Request(Request {
            id: 1,
            client_request_id: Some(client_request_id),
            body: RequestBody::TestIncrement,
        })),
        now,
    );
    assert_eq!(
        *steady.dedupe_lookups.borrow(),
        [(Principal::Device(device), client_request_id)]
    );
}

#[test]
fn unknown_device_is_rejected_with_auth_failed() {
    let env: Ulid = ENV_A.parse().unwrap();
    let device: Ulid = DEVICE_A.parse().unwrap();
    let nonce = Nonce::from_bytes([0x01; Nonce::LEN]);
    let key = key_a();

    let steady = Steady::default();
    let mut session = session_for(steady, env, Listener::WebSocket, nonce);
    send(&mut session, device_hello(device, &key, env, &nonce));

    assert!(!session.is_open());
    assert_eq!(
        drain(&mut session),
        [
            Output::Send(Frame::Control(ControlFrame::Rejected {
                reason: RejectReason::AuthFailed,
            })),
            Output::Close,
        ]
    );
}

#[test]
fn revoked_device_with_valid_signature_is_rejected_with_device_revoked() {
    let env: Ulid = ENV_A.parse().unwrap();
    let device: Ulid = DEVICE_A.parse().unwrap();
    let nonce = Nonce::from_bytes([0x02; Nonce::LEN]);
    let key = key_a();

    let steady = Steady::default();
    steady.devices.borrow_mut().insert(
        device,
        RegisteredDevice {
            public_key: key.public_key(),
            revoked: true,
        },
    );

    let mut session = session_for(steady, env, Listener::WebSocket, nonce);
    send(&mut session, device_hello(device, &key, env, &nonce));

    assert!(!session.is_open());
    assert_eq!(
        drain(&mut session),
        [
            Output::Send(Frame::Control(ControlFrame::Rejected {
                reason: RejectReason::DeviceRevoked,
            })),
            Output::Close,
        ]
    );
}

#[test]
fn bad_signature_for_a_revoked_device_returns_auth_failed_without_leaking_revocation() {
    let env: Ulid = ENV_A.parse().unwrap();
    let device: Ulid = DEVICE_A.parse().unwrap();
    let nonce = Nonce::from_bytes([0x03; Nonce::LEN]);

    let steady = Steady::default();
    steady.devices.borrow_mut().insert(
        device,
        RegisteredDevice {
            public_key: key_a().public_key(),
            revoked: true,
        },
    );

    let mut session = session_for(steady, env, Listener::WebSocket, nonce);
    // Signed with the wrong key.
    send(&mut session, device_hello(device, &key_b(), env, &nonce));

    assert_eq!(
        drain(&mut session),
        [
            Output::Send(Frame::Control(ControlFrame::Rejected {
                reason: RejectReason::AuthFailed,
            })),
            Output::Close,
        ]
    );
}

#[test]
fn signature_bound_to_another_environment_or_device_id_is_rejected() {
    let env_a: Ulid = ENV_A.parse().unwrap();
    let env_b: Ulid = ENV_B.parse().unwrap();
    let device_a: Ulid = DEVICE_A.parse().unwrap();
    let device_b: Ulid = DEVICE_B.parse().unwrap();
    let nonce = Nonce::from_bytes([0x04; Nonce::LEN]);
    let key = key_a();

    let steady = Steady::default();
    steady.devices.borrow_mut().insert(
        device_a,
        RegisteredDevice {
            public_key: key.public_key(),
            revoked: false,
        },
    );

    // Signature created for Environment B, sent to Environment A.
    let mut session = session_for(steady.clone(), env_a, Listener::WebSocket, nonce);
    send(&mut session, device_hello(device_a, &key, env_b, &nonce));
    assert_eq!(
        drain(&mut session),
        [
            Output::Send(Frame::Control(ControlFrame::Rejected {
                reason: RejectReason::AuthFailed,
            })),
            Output::Close,
        ]
    );

    // Signature created for Device B, sent claiming Device A.
    let mut session = session_for(steady, env_a, Listener::WebSocket, nonce);
    send(
        &mut session,
        ControlFrame::Hello(Hello {
            protocol_major: PROTOCOL_MAJOR,
            build: build(),
            capabilities: Capabilities::new(),
            client_kind: ClientKind::Stead,
            auth: Auth::Device {
                device_id: device_a,
                signature: key.sign_device_auth(env_a, &nonce, device_b),
            },
        }),
    );
    assert_eq!(
        drain(&mut session),
        [
            Output::Send(Frame::Control(ControlFrame::Rejected {
                reason: RejectReason::AuthFailed,
            })),
            Output::Close,
        ]
    );
}

#[test]
fn a_second_hello_after_device_auth_closes_with_protocol_error() {
    let env: Ulid = ENV_A.parse().unwrap();
    let device: Ulid = DEVICE_A.parse().unwrap();
    let nonce = Nonce::from_bytes([0x05; Nonce::LEN]);
    let key = key_a();

    let steady = Steady::default();
    steady.devices.borrow_mut().insert(
        device,
        RegisteredDevice {
            public_key: key.public_key(),
            revoked: false,
        },
    );

    let mut session = session_for(steady, env, Listener::WebSocket, nonce);
    send(&mut session, device_hello(device, &key, env, &nonce));
    assert_eq!(
        drain(&mut session),
        [Output::Send(Frame::Control(ControlFrame::Welcome {
            device_id: None
        }))]
    );

    // Replaying hello on the same connection is a protocol error and closes the session.
    send(&mut session, device_hello(device, &key, env, &nonce));
    assert!(!session.is_open());
    let outputs = drain(&mut session);
    assert!(
        matches!(
            outputs.as_slice(),
            [
                Output::Send(Frame::Control(ControlFrame::ProtocolError { .. })),
                Output::Close,
            ]
        ),
        "{outputs:?}"
    );
}

#[test]
fn device_auth_also_works_over_a_local_listener() {
    let env: Ulid = ENV_A.parse().unwrap();
    let device: Ulid = DEVICE_A.parse().unwrap();
    let nonce = Nonce::from_bytes([0x06; Nonce::LEN]);
    let key = key_a();

    let steady = Steady::default();
    steady.devices.borrow_mut().insert(
        device,
        RegisteredDevice {
            public_key: key.public_key(),
            revoked: false,
        },
    );

    let mut session = session_for(steady.clone(), env, Listener::Local, nonce);
    send(&mut session, device_hello(device, &key, env, &nonce));
    assert!(session.is_open());
    assert_eq!(
        drain(&mut session),
        [Output::Send(Frame::Control(ControlFrame::Welcome {
            device_id: None
        }))]
    );
    let client_request_id: UuidV7 = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap();
    send(
        &mut session,
        ControlFrame::Request(Request {
            id: 1,
            client_request_id: Some(client_request_id),
            body: RequestBody::TestIncrement,
        }),
    );
    assert_eq!(
        *steady.dedupe_lookups.borrow(),
        [(Principal::Device(device), client_request_id)]
    );
}

#[test]
fn close_with_reason_queues_close_frame_and_ends_the_session() {
    let env: Ulid = ENV_A.parse().unwrap();
    let device: Ulid = DEVICE_A.parse().unwrap();
    let nonce = Nonce::from_bytes([0x07; Nonce::LEN]);
    let key = key_a();

    let steady = Steady::default();
    steady.devices.borrow_mut().insert(
        device,
        RegisteredDevice {
            public_key: key.public_key(),
            revoked: false,
        },
    );

    let mut session = session_for(steady, env, Listener::Local, nonce);
    send(&mut session, device_hello(device, &key, env, &nonce));
    drain(&mut session);

    session.close_with_reason(CloseReason::StoppedOnRequest);
    assert!(!session.is_open());
    assert_eq!(
        drain(&mut session),
        [
            Output::Send(Frame::Control(ControlFrame::Close {
                reason: CloseReason::StoppedOnRequest,
            })),
            Output::Close,
        ]
    );
    // Calling it a second time does nothing.
    session.close_with_reason(CloseReason::StoppedOnRequest);
    assert_eq!(drain(&mut session), []);
}
