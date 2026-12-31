//! Golden JSON for the handshake's control frames: `server_hello`, `hello`, `welcome` and
//! `rejected`.

use serde_json::{Value, json};
use stead_protocol::handshake::{
    Auth, Build, ClientKind, Ed25519SigningKey, Hello, RejectReason, ServerHello, Upgrade,
    device_auth_challenge,
};
use stead_protocol::{ControlFrame, Ed25519PublicKey, Ed25519Signature, Nonce, Ulid};

/// Asserts that `frame` is exactly `golden` on the wire, both ways.
fn assert_golden(frame: ControlFrame, golden: Value) {
    assert_eq!(serde_json::to_value(&frame).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ControlFrame>(golden).unwrap(),
        frame
    );
}

fn build(version: &str, git_sha: &str) -> Build {
    Build {
        version: version.to_owned(),
        git_sha: git_sha.to_owned(),
    }
}

const SHA: &str = "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be";

#[test]
fn server_hello_carries_the_major_build_environment_id_capabilities_and_nonce() {
    let nonce: Vec<u8> = (0..32).collect();
    assert_golden(
        ControlFrame::ServerHello(ServerHello {
            protocol_major: 0,
            build: build("0.1.0", SHA),
            environment_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
            capabilities: ["a".to_owned(), "b".to_owned()].into(),
            nonce: Nonce::from_bytes(nonce.try_into().unwrap()),
        }),
        json!({
            "type": "server_hello",
            "protocol_major": 0,
            "build": { "version": "0.1.0", "git_sha": SHA },
            "environment_id": "01ARZ3NDEKTSV4RRFFQ69G5FAV",
            "capabilities": ["a", "b"],
            "nonce": "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
        }),
    );
}

#[test]
fn hello_carries_the_major_build_capabilities_client_kind_and_auth() {
    for (client_kind, name) in [
        (ClientKind::Stead, "stead"),
        (ClientKind::Web, "web"),
        (ClientKind::Other, "other"),
    ] {
        assert_golden(
            ControlFrame::Hello(Hello {
                protocol_major: 0,
                build: build("0.1.0", SHA),
                capabilities: Default::default(),
                client_kind,
                auth: Auth::Local,
            }),
            json!({
                "type": "hello",
                "protocol_major": 0,
                "build": { "version": "0.1.0", "git_sha": SHA },
                "capabilities": [],
                "client_kind": name,
                "auth": { "type": "local" },
            }),
        );
    }
}

#[test]
fn hello_carries_device_auth_with_device_id_and_signature() {
    let device_id: Ulid = "01KCRT0000DEVC000000000001".parse().unwrap();
    let signature_hex = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";
    let signature: Ed25519Signature = signature_hex.parse().unwrap();
    assert_golden(
        ControlFrame::Hello(Hello {
            protocol_major: 0,
            build: build("0.1.0", SHA),
            capabilities: Default::default(),
            client_kind: ClientKind::Stead,
            auth: Auth::Device {
                device_id,
                signature,
            },
        }),
        json!({
            "type": "hello",
            "protocol_major": 0,
            "build": { "version": "0.1.0", "git_sha": SHA },
            "capabilities": [],
            "client_kind": "stead",
            "auth": {
                "type": "device",
                "device_id": "01KCRT0000DEVC000000000001",
                "signature": signature_hex,
            },
        }),
    );
}

#[test]
fn an_auth_block_this_build_does_not_know_decodes_as_unsupported() {
    let hello = json!({
        "type": "hello",
        "protocol_major": 0,
        "build": { "version": "0.2.0", "git_sha": SHA },
        "capabilities": [],
        "client_kind": "stead",
        "auth": { "type": "future_auth_kind", "proof": "0123" },
    });
    let ControlFrame::Hello(hello) = serde_json::from_value(hello).unwrap() else {
        panic!("not a hello");
    };
    assert_eq!(hello.auth, Auth::Unsupported);
}

#[test]
fn a_client_kind_this_build_does_not_know_decodes_as_other() {
    // A client of a newer build must still reach the version check, to be told about
    // the build mismatch.
    let hello = json!({
        "type": "hello",
        "protocol_major": 0,
        "build": { "version": "0.2.0", "git_sha": SHA },
        "capabilities": [],
        "client_kind": "desktop",
        "auth": { "type": "local" },
    });
    let ControlFrame::Hello(hello) = serde_json::from_value(hello).unwrap() else {
        panic!("not a hello");
    };
    assert_eq!(hello.client_kind, ClientKind::Other);
}

#[test]
fn welcome_is_just_its_type() {
    assert_golden(
        ControlFrame::Welcome { device_id: None },
        json!({ "type": "welcome" }),
    );
}

#[test]
fn rejected_carries_its_reason() {
    for (upgrade, name) in [
        (Upgrade::Client, "client"),
        (Upgrade::Server, "server"),
        (Upgrade::Either, "either"),
    ] {
        assert_golden(
            ControlFrame::Rejected {
                reason: RejectReason::BuildMismatch {
                    server_build: build("0.1.0", SHA),
                    upgrade,
                },
            },
            json!({
                "type": "rejected",
                "reason": {
                    "type": "build_mismatch",
                    "server_build": { "version": "0.1.0", "git_sha": SHA },
                    "upgrade": name,
                },
            }),
        );
    }
    for (reason, name) in [
        (RejectReason::MajorMismatch, "major_mismatch"),
        (RejectReason::AuthFailed, "auth_failed"),
        (RejectReason::DeviceRevoked, "device_revoked"),
        (RejectReason::LocalAuthNotAllowed, "local_auth_not_allowed"),
    ] {
        assert_golden(
            ControlFrame::Rejected { reason },
            json!({ "type": "rejected", "reason": { "type": name } }),
        );
    }
}

#[test]
fn upgrade_names_the_side_with_the_older_version() {
    let server = build("0.2.0", SHA);
    let cases = [
        ("0.1.9", Upgrade::Client),
        ("0.10.0", Upgrade::Server),
        ("1.0.0", Upgrade::Server),
        ("0.2.0-next.1", Upgrade::Client),
        ("0.2.1-next.1", Upgrade::Server),
        // The same version from another commit: nothing says which is newer.
        ("0.2.0", Upgrade::Either),
        ("not-a-version", Upgrade::Either),
    ];
    for (client_version, upgrade) in cases {
        let client = build(client_version, "0000000000000000000000000000000000000000");
        assert_eq!(
            Upgrade::between(&client, &server),
            upgrade,
            "{client_version}"
        );
    }
}

#[test]
fn prereleases_are_ordered_by_semver_precedence() {
    // The example from semver 2.0.0, item 11, in ascending order.
    let ascending = [
        "1.0.0-alpha",
        "1.0.0-alpha.1",
        "1.0.0-alpha.beta",
        "1.0.0-beta",
        "1.0.0-beta.2",
        "1.0.0-beta.11",
        "1.0.0-rc.1",
        "1.0.0",
    ];
    for pair in ascending.windows(2) {
        let (older, newer) = (build(pair[0], SHA), build(pair[1], SHA));
        assert_eq!(
            Upgrade::between(&older, &newer),
            Upgrade::Client,
            "{pair:?}"
        );
        assert_eq!(
            Upgrade::between(&newer, &older),
            Upgrade::Server,
            "{pair:?}"
        );
    }
}

#[test]
fn device_auth_challenge_is_domain_separated_and_bound_to_env_nonce_and_device() {
    let env: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let nonce: Nonce = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
        .parse()
        .unwrap();
    let device: Ulid = "01KCRT0000DEVC000000000001".parse().unwrap();
    assert_eq!(
        device_auth_challenge(env, &nonce, device),
        b"stead-device-auth-v1\n01ARZ3NDEKTSV4RRFFQ69G5FAV\n000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\n01KCRT0000DEVC000000000001"
    );
}

#[test]
fn ed25519_signing_and_verification_match_rfc_8032_test_vectors() {
    // RFC 8032 section 7.1, test vector 1 (empty message).
    let seed_1: [u8; 32] = [
        0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c,
        0xc4, 0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae,
        0x7f, 0x60,
    ];
    let key_1 = Ed25519SigningKey::from_seed(seed_1);
    let expected_pub_1: Ed25519PublicKey =
        "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
            .parse()
            .unwrap();
    assert_eq!(key_1.public_key(), expected_pub_1);
    let sig_1 = key_1.sign(b"");
    let expected_sig_1: Ed25519Signature = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        .parse()
        .unwrap();
    assert_eq!(sig_1, expected_sig_1);
    assert!(expected_pub_1.verify(b"", &sig_1));
    assert!(!expected_pub_1.verify(b"x", &sig_1));

    // RFC 8032 section 7.1, test vector 2 (1-byte message 0x72).
    let seed_2: [u8; 32] = [
        0x4c, 0xcd, 0x08, 0x9b, 0x28, 0xff, 0x96, 0xda, 0x9d, 0xb6, 0xc3, 0x46, 0xec, 0x11, 0x4e,
        0x0f, 0x5b, 0x8a, 0x31, 0x9f, 0x35, 0xab, 0xa6, 0x24, 0xda, 0x8c, 0xf6, 0xed, 0x4f, 0xb8,
        0xa6, 0xfb,
    ];
    let key_2 = Ed25519SigningKey::from_seed(seed_2);
    let expected_pub_2: Ed25519PublicKey =
        "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c"
            .parse()
            .unwrap();
    assert_eq!(key_2.public_key(), expected_pub_2);
    let sig_2 = key_2.sign(&[0x72]);
    let expected_sig_2: Ed25519Signature = "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00"
        .parse()
        .unwrap();
    assert_eq!(sig_2, expected_sig_2);
    assert!(expected_pub_2.verify(&[0x72], &sig_2));
    assert!(!expected_pub_1.verify(&[0x72], &sig_2));

    // Debug output never reveals the private seed.
    let debug = format!("{key_1:?}");
    assert!(debug.contains(&expected_pub_1.to_string()), "{debug}");
    assert!(!debug.contains("9d61b19d"), "{debug}");

    // Seed round-trips cleanly.
    assert_eq!(key_1.seed_bytes(), seed_1);
}
