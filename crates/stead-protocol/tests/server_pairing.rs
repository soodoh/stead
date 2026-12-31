//! Pairing and revocation against `ServerSession`, for what the conformance fixtures don't cover:
//! the exact limits of a code, what a proof is bound to, what doesn't count as a wrong attempt, and
//! what a revoked Device's connection still gets.

mod common;

use common::{Steady, attach, drain, open_session};
use stead_protocol::codec::Frame;
use stead_protocol::handshake::{
    Auth, Build, Capabilities, ClientKind, Ed25519SigningKey, Hello, PROTOCOL_MAJOR, PairAuth,
    RejectReason, pair_auth_challenge,
};
use stead_protocol::pairing::{DeviceName, DeviceRole, PairingCode, PairingCodeRef};
use stead_protocol::request::{Outcome, Request, RequestBody, Response, ResponseBody};
use stead_protocol::server::{
    DEFAULT_OUTBOUND_QUEUE_BYTES, DEFAULT_SNAPSHOT_CHUNK_BYTES, Listener, NewDevice, Output,
    Principal, RegisteredDevice, ServerConfig, ServerSession, StoredPairingCode,
};
use stead_protocol::{CloseReason, ControlFrame, Nonce, Timestamp, Ulid, UuidV7};

const ENVIRONMENT_ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const OTHER_ENVIRONMENT_ID: &str = "01KCRT0000ENVB000000000002";
const DEVICE_ID: &str = "01KCRT0000DEVC000000000001";
const OTHER_DEVICE_ID: &str = "01KCRT0000DEVC000000000002";
const CODE: &str = "7K3M9QXZ";
const MINUTE: i64 = 60_000;

fn build() -> Build {
    Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    }
}

fn key() -> Ed25519SigningKey {
    Ed25519SigningKey::from_seed([0x11; Ed25519SigningKey::SEED_LEN])
}

fn nonce() -> Nonce {
    Nonce::from_bytes([0x42; Nonce::LEN])
}

fn at(unix_millis: i64) -> Timestamp {
    Timestamp::from_unix_millis(unix_millis).unwrap()
}

/// Steady with one code, minted at 0, whose next Device gets [`DEVICE_ID`].
fn steady_with_a_code() -> Steady {
    let steady = Steady::default();
    steady.pairing_codes.borrow_mut().insert(
        CODE.parse().unwrap(),
        StoredPairingCode {
            expires_at: at(5 * MINUTE),
            wrong_attempts: 0,
            used: false,
        },
    );
    steady
        .next_device_ids
        .borrow_mut()
        .push_back(DEVICE_ID.parse().unwrap());
    steady
}

fn connect(steady: &Steady) -> ServerSession<Steady> {
    let config = ServerConfig {
        environment_id: ENVIRONMENT_ID.parse().unwrap(),
        build: build(),
        capabilities: Capabilities::new(),
        listener: Listener::WebSocket,
        snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
        outbound_queue_bytes: DEFAULT_OUTBOUND_QUEUE_BYTES,
    };
    let mut session = ServerSession::new(config, nonce(), steady.clone());
    // The `server_hello` is out of the way.
    drain(&mut session);
    session
}

fn hello(auth: Auth) -> Hello {
    Hello {
        protocol_major: PROTOCOL_MAJOR,
        build: build(),
        capabilities: Capabilities::new(),
        client_kind: ClientKind::Web,
        auth,
    }
}

/// What a new Device signs. Each test changes the part it is about.
struct Proof {
    environment_id: Ulid,
    nonce: Nonce,
    code: PairingCode,
    device_name: DeviceName,
}

impl Default for Proof {
    fn default() -> Self {
        Self {
            environment_id: ENVIRONMENT_ID.parse().unwrap(),
            nonce: nonce(),
            code: CODE.parse().unwrap(),
            device_name: "phone".parse().unwrap(),
        }
    }
}

/// A `pair` auth block for `code`, whose signature is over `proof`.
fn pair_auth(code: &str, proof: &Proof) -> Auth {
    let public_key = key().public_key();
    let challenge = pair_auth_challenge(
        proof.environment_id,
        &proof.nonce,
        &proof.code,
        &public_key,
        &proof.device_name,
    );
    Auth::Pair(Box::new(PairAuth {
        code: code.parse().unwrap(),
        public_key,
        device_name: "phone".parse().unwrap(),
        signature: key().sign(&challenge),
    }))
}

fn valid_pair_auth() -> Auth {
    pair_auth(CODE, &Proof::default())
}

fn bad_pair_auth() -> Auth {
    let proof = Proof {
        nonce: Nonce::from_bytes([0; Nonce::LEN]),
        ..Proof::default()
    };
    pair_auth(CODE, &proof)
}

/// Sends a `hello` with `auth` on a new connection at `now`, and returns what the server answers.
fn say_hello(steady: &Steady, auth: Auth, now: Timestamp) -> Vec<Output> {
    let mut session = connect(steady);
    session.handle_frame(Frame::Control(ControlFrame::Hello(hello(auth))), now);
    drain(&mut session)
}

fn welcomed(device_id: &str) -> Vec<Output> {
    vec![Output::Send(Frame::Control(ControlFrame::Welcome {
        device_id: Some(device_id.parse().unwrap()),
    }))]
}

fn rejected(reason: RejectReason) -> Vec<Output> {
    vec![
        Output::Send(Frame::Control(ControlFrame::Rejected { reason })),
        Output::Close,
    ]
}

fn closed_as_revoked() -> Vec<Output> {
    vec![
        Output::Send(Frame::Control(ControlFrame::Close {
            reason: CloseReason::DeviceRevoked,
        })),
        Output::Close,
    ]
}

fn send_request(session: &mut ServerSession<Steady>, id: u64, body: RequestBody) {
    let client_request_id: UuidV7 = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap();
    let request = Request {
        id,
        client_request_id: Some(client_request_id),
        body,
    };
    session.handle_frame(Frame::Control(ControlFrame::Request(request)), at(0));
}

/// A connection of a new Device that has just paired.
fn paired_session(steady: &Steady) -> ServerSession<Steady> {
    let mut session = connect(steady);
    let hello = hello(valid_pair_auth());
    session.handle_frame(Frame::Control(ControlFrame::Hello(hello)), at(0));
    assert_eq!(drain(&mut session), welcomed(DEVICE_ID));
    session
}

#[test]
fn a_valid_code_registers_the_device_and_opens_its_connection_as_that_device() {
    let steady = steady_with_a_code();
    let mut session = paired_session(&steady);
    assert!(session.is_open());
    assert_eq!(
        *steady.paired.borrow(),
        [NewDevice {
            name: "phone".parse().unwrap(),
            client_kind: ClientKind::Web,
            role: DeviceRole::Full,
            public_key: key().public_key(),
        }]
    );

    send_request(&mut session, 1, RequestBody::TestIncrement);
    let principals: Vec<Principal> = steady
        .dedupe_lookups
        .borrow()
        .iter()
        .map(|(principal, _)| *principal)
        .collect();
    assert_eq!(principals, [Principal::Device(DEVICE_ID.parse().unwrap())]);
}

#[test]
fn a_code_works_only_once() {
    let steady = steady_with_a_code();
    assert_eq!(
        say_hello(&steady, valid_pair_auth(), at(0)),
        welcomed(DEVICE_ID)
    );
    assert_eq!(
        say_hello(&steady, valid_pair_auth(), at(0)),
        rejected(RejectReason::PairingCodeInvalid)
    );
}

#[test]
fn a_code_works_until_just_before_it_expires() {
    let steady = steady_with_a_code();
    assert_eq!(
        say_hello(&steady, valid_pair_auth(), at(5 * MINUTE)),
        rejected(RejectReason::PairingCodeInvalid)
    );
    assert_eq!(
        say_hello(&steady, valid_pair_auth(), at(5 * MINUTE - 1)),
        welcomed(DEVICE_ID)
    );
}

#[test]
fn a_code_survives_four_wrong_attempts_but_not_five() {
    for (wrong_attempts, then) in [
        (4, welcomed(DEVICE_ID)),
        (5, rejected(RejectReason::PairingCodeInvalid)),
    ] {
        let steady = steady_with_a_code();
        for _ in 0..wrong_attempts {
            assert_eq!(
                say_hello(&steady, bad_pair_auth(), at(0)),
                rejected(RejectReason::AuthFailed)
            );
        }
        assert_eq!(say_hello(&steady, valid_pair_auth(), at(0)), then);
    }
}

#[test]
fn guesses_at_other_codes_do_not_use_up_an_outstanding_one() {
    let steady = steady_with_a_code();
    for guess in 0..20 {
        let code = PairingCode::from_bytes([0, 0, 0, 0, guess]).to_string();
        let proof = Proof {
            code: code.parse().unwrap(),
            ..Proof::default()
        };
        assert_eq!(
            say_hello(&steady, pair_auth(&code, &proof), at(0)),
            rejected(RejectReason::PairingCodeInvalid)
        );
    }
    assert_eq!(
        say_hello(&steady, valid_pair_auth(), at(0)),
        welcomed(DEVICE_ID)
    );
}

#[test]
fn the_proof_holds_for_this_environment_connection_code_and_name_only() {
    let proofs = [
        Proof {
            environment_id: OTHER_ENVIRONMENT_ID.parse().unwrap(),
            ..Proof::default()
        },
        Proof {
            nonce: Nonce::from_bytes([0x43; Nonce::LEN]),
            ..Proof::default()
        },
        Proof {
            code: "00000000".parse().unwrap(),
            ..Proof::default()
        },
        Proof {
            device_name: "laptop".parse().unwrap(),
            ..Proof::default()
        },
    ];
    for proof in &proofs {
        let steady = steady_with_a_code();
        assert_eq!(
            say_hello(&steady, pair_auth(CODE, proof), at(0)),
            rejected(RejectReason::AuthFailed)
        );
        assert_eq!(*steady.paired.borrow(), []);
    }
}

#[test]
fn a_key_that_the_client_does_not_hold_is_not_registered() {
    let steady = steady_with_a_code();
    let Auth::Pair(mut auth) = valid_pair_auth() else {
        unreachable!()
    };
    auth.public_key = Ed25519SigningKey::from_seed([0x22; 32]).public_key();
    let auth = Auth::Pair(auth);
    assert_eq!(
        say_hello(&steady, auth, at(0)),
        rejected(RejectReason::AuthFailed)
    );
    assert_eq!(*steady.paired.borrow(), []);
}

#[test]
fn a_client_of_another_build_does_not_use_up_the_code() {
    let steady = steady_with_a_code();
    let mut other_build = hello(valid_pair_auth());
    other_build.build.version = "0.2.0".to_owned();
    let mut session = connect(&steady);
    session.handle_frame(Frame::Control(ControlFrame::Hello(other_build)), at(0));
    assert!(matches!(
        drain(&mut session).as_slice(),
        [
            Output::Send(Frame::Control(ControlFrame::Rejected {
                reason: RejectReason::BuildMismatch { .. }
            })),
            Output::Close
        ]
    ));
    assert_eq!(
        say_hello(&steady, valid_pair_auth(), at(0)),
        welcomed(DEVICE_ID)
    );
}

#[test]
fn a_code_that_another_connection_uses_first_is_refused() {
    let steady = steady_with_a_code();
    // The store finds in its transaction that the code has just been used.
    steady.next_device_ids.borrow_mut().clear();
    assert_eq!(
        say_hello(&steady, valid_pair_auth(), at(0)),
        rejected(RejectReason::PairingCodeInvalid)
    );
}

fn requests_about_devices() -> [RequestBody; 4] {
    [
        RequestBody::PairMint,
        RequestBody::DevicesList,
        RequestBody::DeviceRevoke {
            device_id: OTHER_DEVICE_ID.parse().unwrap(),
        },
        RequestBody::PairCodeRevoke {
            pairing_code: PairingCodeRef::Code {
                code: CODE.parse().unwrap(),
            },
        },
    ]
}

#[test]
fn local_clients_and_paired_devices_may_mint_list_and_revoke() {
    for body in requests_about_devices() {
        let steady = Steady::default();
        let mut session = open_session(steady.clone(), DEFAULT_OUTBOUND_QUEUE_BYTES);
        send_request(&mut session, 1, body.clone());
        assert_eq!(*steady.begun.borrow(), [1]);

        let steady = steady_with_a_code();
        let mut session = paired_session(&steady);
        send_request(&mut session, 1, body);
        assert_eq!(*steady.begun.borrow(), [1]);
    }
}

#[test]
fn a_client_that_has_not_authenticated_may_not() {
    for body in requests_about_devices() {
        let steady = steady_with_a_code();
        let mut session = connect(&steady);
        send_request(&mut session, 1, body);
        assert!(!session.is_open());
        assert!(steady.begun.borrow().is_empty());
    }
}

#[test]
fn a_revoked_device_may_not_even_before_its_session_hears_of_it() {
    for body in requests_about_devices() {
        let steady = steady_with_a_code();
        let mut session = paired_session(&steady);
        for device in steady.devices.borrow_mut().values_mut() {
            device.revoked = true;
        }
        send_request(&mut session, 1, body);
        assert!(steady.begun.borrow().is_empty());
        assert_eq!(drain(&mut session), closed_as_revoked());
        assert!(!session.is_open());
    }
}

#[test]
fn revoking_a_device_closes_its_connections_and_no_others() {
    let steady = steady_with_a_code();
    let mut revoked = paired_session(&steady);
    let mut local = open_session(steady.clone(), DEFAULT_OUTBOUND_QUEUE_BYTES);
    let other_device: Ulid = OTHER_DEVICE_ID.parse().unwrap();
    steady.devices.borrow_mut().insert(
        other_device,
        RegisteredDevice {
            public_key: key().public_key(),
            revoked: false,
        },
    );
    let mut other = connect(&steady);
    let auth = Auth::Device {
        device_id: other_device,
        signature: key().sign_device_auth(ENVIRONMENT_ID.parse().unwrap(), &nonce(), other_device),
    };
    other.handle_frame(Frame::Control(ControlFrame::Hello(hello(auth))), at(0));
    drain(&mut other);

    for session in [&mut revoked, &mut local, &mut other] {
        session.device_revoked(DEVICE_ID.parse().unwrap());
    }
    assert_eq!(drain(&mut revoked), closed_as_revoked());
    assert!(!revoked.is_open());
    for session in [&mut local, &mut other] {
        assert_eq!(drain(session), []);
        assert!(session.is_open());
    }
    // Hearing of it again changes nothing.
    revoked.device_revoked(DEVICE_ID.parse().unwrap());
    assert_eq!(drain(&mut revoked), []);
}

#[test]
fn a_device_revoked_right_after_it_pairs_still_learns_its_id() {
    // Without it the client would try the used code again, and never hear that it was revoked.
    let steady = steady_with_a_code();
    let mut session = connect(&steady);
    let hello = hello(valid_pair_auth());
    session.handle_frame(Frame::Control(ControlFrame::Hello(hello)), at(0));
    session.device_revoked(DEVICE_ID.parse().unwrap());
    assert_eq!(
        drain(&mut session),
        [welcomed(DEVICE_ID), closed_as_revoked()].concat()
    );
}

#[test]
fn a_revoked_device_gets_its_answers_but_nothing_more_of_its_streams() {
    let steady = steady_with_a_code();
    let mut session = paired_session(&steady);
    attach(&mut session, 1);
    let view = steady.attached.borrow()[0];
    session.terminal_output(view, b"secret");
    send_request(&mut session, 2, RequestBody::PairMint);
    let answer = Outcome::Result(ResponseBody::DeviceRevoked);
    session.answer_later(2, answer.clone());
    session.terminal_output(view, b"more");

    session.device_revoked(DEVICE_ID.parse().unwrap());
    let outputs = drain(&mut session);
    let [attached, answered, closed @ ..] = outputs.as_slice() else {
        panic!("{outputs:?}");
    };
    assert!(matches!(
        attached,
        Output::Send(Frame::Control(ControlFrame::Response(Response {
            id: 1,
            ..
        })))
    ));
    assert_eq!(
        *answered,
        Output::Send(Frame::Control(ControlFrame::Response(Response {
            id: 2,
            outcome: answer,
        })))
    );
    assert_eq!(closed, closed_as_revoked());
}

#[test]
fn device_seen_fires_on_authenticated_device_handshake_and_activity_only() {
    let steady = Steady::default();
    let device_id: Ulid = DEVICE_ID.parse().unwrap();
    steady.devices.borrow_mut().insert(
        device_id,
        RegisteredDevice {
            public_key: key().public_key(),
            revoked: false,
        },
    );

    // Failed signature does not record activity.
    let mut bad = connect(&steady);
    let bad_auth = Auth::Device {
        device_id,
        signature: key().sign_device_auth(
            ENVIRONMENT_ID.parse().unwrap(),
            &Nonce::from_bytes([0; Nonce::LEN]),
            device_id,
        ),
    };
    bad.handle_frame(Frame::Control(ControlFrame::Hello(hello(bad_auth))), at(10));
    assert_eq!(drain(&mut bad), rejected(RejectReason::AuthFailed));
    assert!(steady.devices_seen.borrow().is_empty());

    // Valid device auth records activity at handshake time, and on later requests and stream input.
    let mut session = connect(&steady);
    let auth = Auth::Device {
        device_id,
        signature: key().sign_device_auth(ENVIRONMENT_ID.parse().unwrap(), &nonce(), device_id),
    };
    session.handle_frame(Frame::Control(ControlFrame::Hello(hello(auth))), at(100));
    assert!(session.is_open());
    session.handle_frame(
        Frame::Control(ControlFrame::Request(Request {
            id: 1,
            client_request_id: None,
            body: RequestBody::Ping,
        })),
        at(200),
    );
    session.handle_frame(
        Frame::Stream {
            stream_id: 1,
            bytes: b"hi".to_vec(),
        },
        at(300),
    );
    assert_eq!(
        *steady.devices_seen.borrow(),
        [
            (device_id, at(100)),
            (device_id, at(200)),
            (device_id, at(300))
        ]
    );

    // A revoked Device sending a device request is closed without recording activity.
    steady
        .devices
        .borrow_mut()
        .get_mut(&device_id)
        .unwrap()
        .revoked = true;
    session.handle_frame(
        Frame::Control(ControlFrame::Request(Request {
            id: 2,
            client_request_id: None,
            body: RequestBody::DevicesList,
        })),
        at(400),
    );
    assert!(!session.is_open());
    assert_eq!(
        *steady.devices_seen.borrow(),
        [
            (device_id, at(100)),
            (device_id, at(200)),
            (device_id, at(300))
        ]
    );
}
