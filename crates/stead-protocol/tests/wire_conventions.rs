//! The wire conventions for values inside control frames: RFC 3339 UTC millisecond
//! timestamps, ULIDs for Steady-assigned ids and UUIDv7s for client request ids, all
//! carried as JSON strings.

use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt::Debug;
use stead_protocol::{Ed25519PublicKey, Ed25519Signature, Nonce, Timestamp, Ulid, UuidV7};

/// Asserts that `value` is the JSON string `text`, both ways.
fn assert_json_string<T>(value: &T, text: &str)
where
    T: Serialize + DeserializeOwned + PartialEq + Debug,
{
    let json = format!("\"{text}\"");
    assert_eq!(serde_json::to_string(value).unwrap(), json);
    assert_eq!(&serde_json::from_str::<T>(&json).unwrap(), value);
}

/// Asserts that the JSON string `text` doesn't decode as a `T`.
fn assert_rejected<T: DeserializeOwned + Debug>(text: &str) {
    let result = serde_json::from_str::<T>(&format!("\"{text}\""));
    assert!(result.is_err(), "{text:?} decoded as {result:?}");
}

#[test]
fn timestamps_are_rfc_3339_utc_with_milliseconds() {
    let cases = [
        (0, "1970-01-01T00:00:00.000Z"),
        (-1, "1969-12-31T23:59:59.999Z"),
        (951_782_400_000, "2000-02-29T00:00:00.000Z"),
        (1_700_000_000_123, "2023-11-14T22:13:20.123Z"),
        (-62_167_219_200_000, "0000-01-01T00:00:00.000Z"),
        (253_402_300_799_999, "9999-12-31T23:59:59.999Z"),
    ];
    for (millis, text) in cases {
        let timestamp = Timestamp::from_unix_millis(millis).unwrap();
        assert_eq!(timestamp.unix_millis(), millis);
        assert_eq!(timestamp.to_string(), text);
        assert_json_string(&timestamp, text);
    }
}

#[test]
fn timestamps_across_years_0000_to_9999_round_trip_through_their_text() {
    // Steps of a little over 5 days move the time of day and the day of the month too.
    let step = 5 * 86_400_000 + 3_723_001;
    let mut millis = -62_167_219_200_000;
    while let Some(timestamp) = Timestamp::from_unix_millis(millis) {
        let text = timestamp.to_string();
        assert_eq!(text.parse::<Timestamp>(), Ok(timestamp), "{text}");
        millis += step;
    }
}

#[test]
fn timestamps_outside_years_0000_to_9999_do_not_exist() {
    assert_eq!(Timestamp::from_unix_millis(-62_167_219_200_001), None);
    assert_eq!(Timestamp::from_unix_millis(253_402_300_800_000), None);
}

#[test]
fn timestamps_in_any_other_form_are_rejected() {
    for text in [
        "2023-11-14T22:13:20Z",
        "2023-11-14T22:13:20.12Z",
        "2023-11-14T22:13:20.123456Z",
        "2023-11-14T22:13:20.123+00:00",
        "2023-11-14 22:13:20.123Z",
        "2023-11-14t22:13:20.123z",
        "2023-02-29T00:00:00.000Z",
        "2023-04-31T00:00:00.000Z",
        "2023-13-01T00:00:00.000Z",
        "2023-11-14T24:00:00.000Z",
        "2023-11-14T23:60:00.000Z",
        "2016-12-31T23:59:60.000Z",
        "+2023-11-14T22:13:20.123Z",
        "2023-11-14T22:13:2.1234Z",
    ] {
        assert_rejected::<Timestamp>(text);
    }
}

#[test]
fn ulids_are_26_uppercase_crockford_base32_characters() {
    let cases = [
        (0, "00000000000000000000000000"),
        (31, "0000000000000000000000000Z"),
        (32, "00000000000000000000000010"),
        (u128::MAX, "7ZZZZZZZZZZZZZZZZZZZZZZZZZ"),
    ];
    for (value, text) in cases {
        let ulid = Ulid::from_u128(value);
        assert_eq!(ulid.to_u128(), value);
        assert_eq!(ulid.to_string(), text);
        assert_json_string(&ulid, text);
    }
    let example: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    assert_json_string(&example, "01ARZ3NDEKTSV4RRFFQ69G5FAV");
}

#[test]
fn ulids_in_any_other_form_are_rejected() {
    for text in [
        "01arz3ndektsv4rrffq69g5fav",
        "01ARZ3NDEKTSV4RRFFQ69G5FA",
        "01ARZ3NDEKTSV4RRFFQ69G5FAVX",
        "01ARZ3NDEKTSV4RRFFQ69G5FAI",
        "01ARZ3NDEKTSV4RRFFQ69G5FAL",
        "01ARZ3NDEKTSV4RRFFQ69G5FAO",
        "01ARZ3NDEKTSV4RRFFQ69G5FAU",
        "8ZZZZZZZZZZZZZZZZZZZZZZZZZ",
    ] {
        assert_rejected::<Ulid>(text);
    }
}

#[test]
fn uuid_v7s_are_lowercase_hyphenated_hex() {
    // The UUIDv7 example from RFC 9562, appendix A.6.
    let text = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f";
    let uuid = UuidV7::from_u128(0x017f_22e2_79b0_7cc3_98c4_dc0c_0c07_398f).unwrap();
    assert_eq!(uuid.to_u128(), 0x017f_22e2_79b0_7cc3_98c4_dc0c_0c07_398f);
    assert_eq!(uuid.to_string(), text);
    assert_json_string(&uuid, text);
}

#[test]
fn uuids_that_are_not_version_7_do_not_exist_as_uuid_v7s() {
    // The UUIDv4 example from RFC 9562, appendix A.3.
    assert_eq!(
        UuidV7::from_u128(0x9191_08f7_52d1_4320_9bac_f847_db41_48a8),
        None
    );
    // Version 7, but not the RFC 9562 variant.
    assert_eq!(
        UuidV7::from_u128(0x017f_22e2_79b0_7cc3_08c4_dc0c_0c07_398f),
        None
    );
}

#[test]
fn uuid_v7s_in_any_other_form_are_rejected() {
    for text in [
        "919108f7-52d1-4320-9bac-f847db4148a8",
        "017f22e2-79b0-7cc3-08c4-dc0c0c07398f",
        "017F22E2-79B0-7CC3-98C4-DC0C0C07398F",
        "017f22e279b07cc398c4dc0c0c07398f",
        "{017f22e2-79b0-7cc3-98c4-dc0c0c07398f}",
        "017f22e2-79b0-7cc3-98c4-dc0c0c07398",
        "017f22e2-79b07-cc3-98c4-dc0c0c07398f",
        "017f22e2-79b0-7cc3-98c4-dc0c0c07398g",
        "+17f22e2-79b0-7cc3-98c4-dc0c0c07398f",
    ] {
        assert_rejected::<UuidV7>(text);
    }
}

#[test]
fn a_wire_value_that_is_not_a_string_is_rejected() {
    assert!(serde_json::from_str::<Timestamp>("1700000000123").is_err());
    assert!(serde_json::from_str::<Ulid>("0").is_err());
    assert!(serde_json::from_str::<UuidV7>("null").is_err());
}

const NONCE: &str = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";

#[test]
fn nonces_are_64_lowercase_hex_digits() {
    let bytes: [u8; Nonce::LEN] = std::array::from_fn(|i| i as u8);
    let nonce = Nonce::from_bytes(bytes);
    assert_eq!(nonce.as_bytes(), &bytes);
    assert_eq!(nonce.to_string(), NONCE);
    assert_json_string(&nonce, NONCE);
}

#[test]
fn nonces_in_any_other_form_are_rejected() {
    for bad in [
        &NONCE[..62],
        &format!("{NONCE}00"),
        &NONCE.to_uppercase(),
        &NONCE.replace('0', "g"),
    ] {
        assert_rejected::<Nonce>(bad);
    }
}

const PUBLIC_KEY: &str = "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a";

#[test]
fn ed25519_public_keys_are_64_lowercase_hex_digits() {
    let key: Ed25519PublicKey = PUBLIC_KEY.parse().unwrap();
    assert_eq!(key.as_bytes()[0], 0xd7);
    assert_eq!(key.as_bytes()[31], 0x1a);
    assert_eq!(Ed25519PublicKey::from_bytes(*key.as_bytes()), key);
    assert_eq!(key.to_string(), PUBLIC_KEY);
    assert_json_string(&key, PUBLIC_KEY);
}

#[test]
fn ed25519_public_keys_in_any_other_form_are_rejected() {
    for bad in [
        &PUBLIC_KEY[..62],
        &format!("{PUBLIC_KEY}00"),
        &PUBLIC_KEY.to_uppercase(),
        &PUBLIC_KEY.replace('d', "g"),
    ] {
        assert_rejected::<Ed25519PublicKey>(bad);
    }
}

const SIGNATURE: &str = "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b";

#[test]
fn ed25519_signatures_are_128_lowercase_hex_digits() {
    let signature: Ed25519Signature = SIGNATURE.parse().unwrap();
    assert_eq!(signature.as_bytes()[0], 0xe5);
    assert_eq!(signature.as_bytes()[63], 0x0b);
    assert_eq!(
        Ed25519Signature::from_bytes(*signature.as_bytes()),
        signature
    );
    assert_eq!(signature.to_string(), SIGNATURE);
    assert_json_string(&signature, SIGNATURE);
}

#[test]
fn ed25519_signatures_in_any_other_form_are_rejected() {
    for bad in [
        &SIGNATURE[..126],
        &format!("{SIGNATURE}00"),
        &SIGNATURE.to_uppercase(),
        &SIGNATURE.replace('e', "g"),
    ] {
        assert_rejected::<Ed25519Signature>(bad);
    }
}
