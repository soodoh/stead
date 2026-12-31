//! Golden JSON for pairing and Devices: `pair` auth, `welcome` with the new Device's id, and the
//! requests that mint and revoke pairing codes and list and revoke Devices. Also the pairing
//! code, Device name and pairing link they carry.

use serde_json::{Value, json};
use stead_protocol::handshake::{
    Auth, Build, ClientKind, Ed25519SigningKey, Hello, PairAuth, RejectReason, pair_auth_challenge,
};
use stead_protocol::pairing::{
    Device, DeviceName, DeviceRole, OutstandingPairingCode, PairingCode, PairingCodeRef,
    PairingLink,
};
use stead_protocol::request::{
    ErrorCode, Outcome, Request, RequestBody, RequestError, Response, ResponseBody,
};
use stead_protocol::{CloseReason, ControlFrame, Nonce, Ulid};

const ENVIRONMENT_ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const DEVICE_ID: &str = "01KCRT0000DEVC000000000001";
const CODE_ID: &str = "01KCRT0000C0DE000000000001";
const CODE: &str = "7K3M9QXZ";
const CLIENT_REQUEST_ID: &str = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f";

/// Asserts that `frame` is exactly `golden` on the wire, both ways.
fn assert_golden(frame: ControlFrame, golden: Value) {
    assert_eq!(serde_json::to_value(&frame).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ControlFrame>(golden).unwrap(),
        frame
    );
}

fn assert_golden_request(body: RequestBody, golden: Value) {
    let mutates = body.mutates();
    let mut frame = json!({ "type": "request", "id": 7, "body": golden });
    if mutates {
        frame["client_request_id"] = json!(CLIENT_REQUEST_ID);
    }
    assert_golden(
        ControlFrame::Request(Request {
            id: 7,
            client_request_id: mutates.then(|| CLIENT_REQUEST_ID.parse().unwrap()),
            body,
        }),
        frame,
    );
}

fn assert_golden_result(result: ResponseBody, golden: Value) {
    assert_golden(
        ControlFrame::Response(Response {
            id: 7,
            outcome: Outcome::Result(result),
        }),
        json!({ "type": "response", "id": 7, "result": golden }),
    );
}

fn code() -> PairingCode {
    CODE.parse().unwrap()
}

#[test]
fn a_pairing_code_is_40_random_bits_as_8_crockford_characters() {
    let cases = [
        ([0x00, 0x00, 0x00, 0x00, 0x00], "00000000"),
        ([0xff, 0xff, 0xff, 0xff, 0xff], "ZZZZZZZZ"),
        // 00000 00001 00010 00011 00100 00101 00110 00111
        ([0x00, 0x44, 0x32, 0x14, 0xc7], "01234567"),
    ];
    for (bytes, text) in cases {
        let code = PairingCode::from_bytes(bytes);
        assert_eq!(code.to_string(), text);
        assert_eq!(text.parse(), Ok(code.clone()));
        assert_eq!(serde_json::to_value(&code).unwrap(), json!(text));
    }
}

#[test]
fn a_pairing_code_in_any_other_form_is_refused_without_repeating_it() {
    // Crockford base32 has no I, L, O or U.
    for bad in ["7K3M9QX", "7K3M9QXZ0", "7k3m9qxz", "7K3M-9QXZ", "7K3M9QXO"] {
        let error = serde_json::from_value::<PairingCode>(json!(bad)).unwrap_err();
        assert!(!error.to_string().contains(bad), "{error}");
    }
}

#[test]
fn debug_output_does_not_give_a_pairing_code_away() {
    let link = PairingLink::new(
        "steady.example.com",
        ENVIRONMENT_ID.parse().unwrap(),
        code(),
    );
    let debug = format!("{:?} {:?}", code(), link.unwrap());
    assert!(!debug.contains(CODE), "{debug}");
}

#[test]
fn a_device_name_is_short_text_on_one_line() {
    for good in ["work-mac", "iPhone · Safari", &"x".repeat(128)] {
        let name: DeviceName = good.parse().unwrap();
        assert_eq!(name.as_str(), good);
        assert_eq!(serde_json::to_value(&name).unwrap(), json!(good));
        assert_eq!(
            serde_json::from_value::<DeviceName>(json!(good)).unwrap(),
            name
        );
    }
    for bad in [
        "",
        " ",
        " work-mac",
        "work-mac ",
        "work\nmac",
        "\u{1b}[2Jwork-mac",
        &"x".repeat(129),
    ] {
        assert!(bad.parse::<DeviceName>().is_err(), "{bad:?}");
        assert!(
            serde_json::from_value::<DeviceName>(json!(bad)).is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn a_pairing_link_carries_the_environment_and_the_code_in_its_fragment() {
    let environment_id: Ulid = ENVIRONMENT_ID.parse().unwrap();
    let cases = [
        ("steady.example.com", "steady.example.com"),
        ("steady.example.com:8443", "steady.example.com:8443"),
        // The default port says nothing.
        ("steady.example.com:443", "steady.example.com"),
        ("100.64.0.7:7443", "100.64.0.7:7443"),
        ("[fd7a:115c:a1e0::1]:8443", "[fd7a:115c:a1e0::1]:8443"),
        ("[fd7a:115c:a1e0::443]", "[fd7a:115c:a1e0::443]"),
    ];
    for (host, in_link) in cases {
        let link = PairingLink::new(host, environment_id, code()).unwrap();
        let text = format!("https://{in_link}/pair#env={ENVIRONMENT_ID}&code={CODE}");
        assert_eq!(link.to_string(), text);
        assert_eq!(serde_json::to_value(&link).unwrap(), json!(text));
        let parsed: PairingLink = text.parse().unwrap();
        assert_eq!(parsed, link);
        assert_eq!(parsed.route_host(), in_link);
        assert_eq!(parsed.environment_id(), environment_id);
        assert_eq!(parsed.code(), &code());
    }
}

#[test]
fn a_pairing_link_needs_a_plain_host() {
    let environment_id: Ulid = ENVIRONMENT_ID.parse().unwrap();
    for bad in [
        "",
        ":8443",
        "steady.example.com:",
        "steady.example.com:https",
        "steady.example.com:70000",
        "steady.example.com:0",
        "https://steady.example.com",
        "steady.example.com/x",
        "me@steady.example.com",
        "steady.example.com#",
        "steady example.com",
        "fd7a:115c:a1e0::1",
        "[fd7a:115c:a1e0::1",
        "[steady.example.com]",
    ] {
        assert!(
            PairingLink::new(bad, environment_id, code()).is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn text_that_is_no_pairing_link_is_refused() {
    let fragment = format!("env={ENVIRONMENT_ID}&code={CODE}");
    for bad in [
        String::new(),
        format!("http://steady.example.com/pair#{fragment}"),
        format!("https://steady.example.com/pair?{fragment}"),
        format!("https://steady.example.com/other#{fragment}"),
        format!("https://steady.example.com/pair#code={CODE}"),
        format!("https://steady.example.com/pair#env={ENVIRONMENT_ID}"),
        format!("https://steady.example.com/pair#{fragment}&more=1"),
        // Not as Steady writes them.
        format!("https://steady.example.com:443/pair#{fragment}"),
        format!("https://steady.example.com:08443/pair#{fragment}"),
    ] {
        assert!(bad.parse::<PairingLink>().is_err(), "{bad:?}");
    }
}

#[test]
fn the_pair_auth_challenge_has_its_own_domain_and_binds_everything_the_device_sends() {
    let nonce: Nonce = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"
        .parse()
        .unwrap();
    let public_key = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        .parse()
        .unwrap();
    let challenge = pair_auth_challenge(
        ENVIRONMENT_ID.parse().unwrap(),
        &nonce,
        &code(),
        &public_key,
        &"iPhone · Safari".parse().unwrap(),
    );
    assert_eq!(
        String::from_utf8(challenge).unwrap(),
        "stead-pair-auth-v1\n01ARZ3NDEKTSV4RRFFQ69G5FAV\n000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f\n7K3M9QXZ\nd75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a\niPhone · Safari"
    );
}

#[test]
fn hello_carries_pair_auth_with_the_code_key_name_and_signature() {
    let key = Ed25519SigningKey::from_seed([0x11; Ed25519SigningKey::SEED_LEN]);
    let signature = key.sign(b"any");
    let build = Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    };
    assert_golden(
        ControlFrame::Hello(Hello {
            protocol_major: 0,
            build: build.clone(),
            capabilities: Default::default(),
            client_kind: ClientKind::Web,
            auth: Auth::Pair(Box::new(PairAuth {
                code: code(),
                public_key: key.public_key(),
                device_name: "iPhone · Safari".parse().unwrap(),
                signature,
            })),
        }),
        json!({
            "type": "hello",
            "protocol_major": 0,
            "build": build,
            "capabilities": [],
            "client_kind": "web",
            "auth": {
                "type": "pair",
                "code": CODE,
                "public_key": key.public_key().to_string(),
                "device_name": "iPhone · Safari",
                "signature": signature.to_string(),
            },
        }),
    );
}

#[test]
fn welcome_carries_the_device_id_after_pairing_only() {
    assert_golden(
        ControlFrame::Welcome { device_id: None },
        json!({ "type": "welcome" }),
    );
    assert_golden(
        ControlFrame::Welcome {
            device_id: Some(DEVICE_ID.parse().unwrap()),
        },
        json!({ "type": "welcome", "device_id": DEVICE_ID }),
    );
}

#[test]
fn a_bad_code_and_a_revoked_device_have_reasons_of_their_own() {
    assert_golden(
        ControlFrame::Rejected {
            reason: RejectReason::PairingCodeInvalid,
        },
        json!({ "type": "rejected", "reason": { "type": "pairing_code_invalid" } }),
    );
    assert_golden(
        ControlFrame::Close {
            reason: CloseReason::DeviceRevoked,
        },
        json!({ "type": "close", "reason": "device_revoked" }),
    );
}

#[test]
fn pair_mint_is_answered_with_the_code_and_a_link_if_steady_knows_its_address() {
    assert!(RequestBody::PairMint.mutates());
    assert_golden_request(RequestBody::PairMint, json!({ "type": "pair_mint" }));
    let environment_id: Ulid = ENVIRONMENT_ID.parse().unwrap();
    let minted = |link| ResponseBody::PairMinted {
        code_id: CODE_ID.parse().unwrap(),
        code: code(),
        expires_at: "2026-01-01T00:05:00.000Z".parse().unwrap(),
        environment_id,
        link,
    };
    let mut golden = json!({
        "type": "pair_minted",
        "code_id": CODE_ID,
        "code": CODE,
        "expires_at": "2026-01-01T00:05:00.000Z",
        "environment_id": ENVIRONMENT_ID,
    });
    assert_golden_result(minted(None), golden.clone());
    golden["link"] = json!(format!(
        "https://steady.example.com:8443/pair#env={ENVIRONMENT_ID}&code={CODE}"
    ));
    let link = PairingLink::new("steady.example.com:8443", environment_id, code()).unwrap();
    assert_golden_result(minted(Some(Box::new(link))), golden);
}

#[test]
fn devices_list_is_answered_with_devices_and_outstanding_codes() {
    assert!(!RequestBody::DevicesList.mutates());
    assert_golden_request(RequestBody::DevicesList, json!({ "type": "devices_list" }));
    let device = Device {
        id: DEVICE_ID.parse().unwrap(),
        name: "work-mac".parse().unwrap(),
        client_kind: ClientKind::Stead,
        role: DeviceRole::Full,
        paired_at: "2026-01-01T00:00:00.000Z".parse().unwrap(),
        last_seen_at: None,
        last_route: None,
        push_enabled: false,
    };
    let seen = Device {
        last_seen_at: Some("2026-01-02T00:00:00.000Z".parse().unwrap()),
        last_route: Some("steady.example.com:8443".to_owned()),
        push_enabled: true,
        ..device.clone()
    };
    assert_golden_result(
        ResponseBody::DevicesList {
            devices: vec![device, seen],
            pairing_codes: vec![OutstandingPairingCode {
                id: CODE_ID.parse().unwrap(),
                minted_at: "2026-01-01T00:00:00.000Z".parse().unwrap(),
                expires_at: "2026-01-01T00:05:00.000Z".parse().unwrap(),
            }],
        },
        json!({
            "type": "devices_list",
            "devices": [
                {
                    "id": DEVICE_ID,
                    "name": "work-mac",
                    "client_kind": "stead",
                    "role": "full",
                    "paired_at": "2026-01-01T00:00:00.000Z",
                    "push_enabled": false,
                },
                {
                    "id": DEVICE_ID,
                    "name": "work-mac",
                    "client_kind": "stead",
                    "role": "full",
                    "paired_at": "2026-01-01T00:00:00.000Z",
                    "last_seen_at": "2026-01-02T00:00:00.000Z",
                    "last_route": "steady.example.com:8443",
                    "push_enabled": true,
                },
            ],
            "pairing_codes": [{
                "id": CODE_ID,
                "minted_at": "2026-01-01T00:00:00.000Z",
                "expires_at": "2026-01-01T00:05:00.000Z",
            }],
        }),
    );
}

#[test]
fn a_role_this_build_does_not_know_decodes_as_unknown() {
    let role: DeviceRole = serde_json::from_value(json!("read_only")).unwrap();
    assert_eq!(role, DeviceRole::Unknown);
}

#[test]
fn devices_and_pairing_codes_can_be_revoked() {
    let device_revoke = RequestBody::DeviceRevoke {
        device_id: DEVICE_ID.parse().unwrap(),
    };
    assert!(device_revoke.mutates());
    assert_golden_request(
        device_revoke,
        json!({ "type": "device_revoke", "device_id": DEVICE_ID }),
    );
    assert_golden_result(
        ResponseBody::DeviceRevoked,
        json!({ "type": "device_revoked" }),
    );

    let by_code = RequestBody::PairCodeRevoke {
        pairing_code: PairingCodeRef::Code { code: code() },
    };
    assert!(by_code.mutates());
    assert_golden_request(
        by_code,
        json!({ "type": "pair_code_revoke", "pairing_code": { "type": "code", "code": CODE } }),
    );
    assert_golden_request(
        RequestBody::PairCodeRevoke {
            pairing_code: PairingCodeRef::Id {
                id: CODE_ID.parse().unwrap(),
            },
        },
        json!({ "type": "pair_code_revoke", "pairing_code": { "type": "id", "id": CODE_ID } }),
    );
    assert_golden_result(
        ResponseBody::PairCodeRevoked,
        json!({ "type": "pair_code_revoked" }),
    );
}

#[test]
fn revoking_what_is_not_there_has_typed_errors() {
    for (code, name) in [
        (ErrorCode::UnknownDevice, "unknown_device"),
        (ErrorCode::UnknownPairingCode, "unknown_pairing_code"),
        (ErrorCode::DeviceRevoked, "device_revoked"),
    ] {
        assert_golden(
            ControlFrame::Response(Response {
                id: 7,
                outcome: Outcome::Error(RequestError::new(code, "there is none")),
            }),
            json!({
                "type": "response",
                "id": 7,
                "error": { "code": name, "message": "there is none" },
            }),
        );
    }
}
