//! Values that control frames carry as JSON strings, in exactly one canonical form each, so
//! that equal values always encode to equal bytes.

use std::fmt;
use std::str::FromStr;

use serde::de::{Deserializer, Error as _, Unexpected};
use serde::{Deserialize, Serialize, Serializer};

/// A string that isn't the canonical form of the value it should hold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseWireValueError {
    expected: &'static str,
}

impl ParseWireValueError {
    pub(crate) fn expected(expected: &'static str) -> Self {
        Self { expected }
    }
}

impl fmt::Display for ParseWireValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "expected {}", self.expected)
    }
}

impl std::error::Error for ParseWireValueError {}

/// Serializes a wire value through its `Display`, and deserializes it through its
/// `FromStr`.
macro_rules! string_on_the_wire {
    ($type:ty, $expected:expr) => {
        impl Serialize for $type {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl<'de> Deserialize<'de> for $type {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let text = String::deserialize(deserializer)?;
                text.parse()
                    .map_err(|_| D::Error::invalid_value(Unexpected::Str(&text), &$expected))
            }
        }

        impl FromStr for $type {
            type Err = ParseWireValueError;

            fn from_str(text: &str) -> Result<Self, Self::Err> {
                Self::parse(text.as_bytes()).ok_or(ParseWireValueError {
                    expected: $expected,
                })
            }
        }
    };
}

/// An instant, to the millisecond, between years 0000 and 9999 UTC.
///
/// On the wire it is RFC 3339 in UTC with exactly three fractional digits, such as
/// `2023-11-14T22:13:20.123Z`. Other offsets, precisions and leap seconds are rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(type = "string"))]
pub struct Timestamp {
    unix_millis: i64,
}

const MILLIS_PER_DAY: i64 = 86_400_000;
/// 0000-01-01T00:00:00.000Z.
const MIN_UNIX_MILLIS: i64 = -62_167_219_200_000;
/// 9999-12-31T23:59:59.999Z.
const MAX_UNIX_MILLIS: i64 = 253_402_300_799_999;

impl Timestamp {
    /// The timestamp `unix_millis` milliseconds after the Unix epoch, or `None` outside
    /// years 0000 to 9999.
    pub fn from_unix_millis(unix_millis: i64) -> Option<Self> {
        (MIN_UNIX_MILLIS..=MAX_UNIX_MILLIS)
            .contains(&unix_millis)
            .then_some(Self { unix_millis })
    }

    /// Milliseconds since the Unix epoch.
    pub fn unix_millis(self) -> i64 {
        self.unix_millis
    }

    /// Parses exactly `YYYY-MM-DDTHH:MM:SS.sssZ`.
    fn parse(text: &[u8]) -> Option<Self> {
        let text: &[u8; 24] = text.try_into().ok()?;
        let separators = [
            (4, b'-'),
            (7, b'-'),
            (10, b'T'),
            (13, b':'),
            (16, b':'),
            (19, b'.'),
            (23, b'Z'),
        ];
        if separators.iter().any(|&(at, byte)| text[at] != byte) {
            return None;
        }
        let number = |from: usize, to: usize| -> Option<i64> {
            text[from..to].iter().try_fold(0, |value, &byte| {
                byte.is_ascii_digit()
                    .then(|| value * 10 + i64::from(byte - b'0'))
            })
        };
        let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
        let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
        let millis = number(20, 23)?;
        if !(1..=12).contains(&month)
            || !(1..=days_in_month(year, month)).contains(&day)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return None;
        }
        let millis_of_day = ((hour * 60 + minute) * 60 + second) * 1000 + millis;
        Self::from_unix_millis(days_from_civil(year, month, day) * MILLIS_PER_DAY + millis_of_day)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let days = self.unix_millis.div_euclid(MILLIS_PER_DAY);
        let millis_of_day = self.unix_millis.rem_euclid(MILLIS_PER_DAY);
        let (year, month, day) = civil_from_days(days);
        let seconds_of_day = millis_of_day / 1000;
        write!(
            f,
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
            seconds_of_day / 3600,
            seconds_of_day / 60 % 60,
            seconds_of_day % 60,
            millis_of_day % 1000,
        )
    }
}

string_on_the_wire!(
    Timestamp,
    "an RFC 3339 UTC timestamp with milliseconds, such as 2023-11-14T22:13:20.123Z"
);

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Days from 1970-01-01 to a proleptic Gregorian date, after Howard Hinnant's
/// `days_from_civil`.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The proleptic Gregorian date `days` after 1970-01-01, after Howard Hinnant's
/// `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// A ULID, the form of every id Steady assigns.
///
/// On the wire it is 26 uppercase Crockford base32 characters, such as
/// `01ARZ3NDEKTSV4RRFFQ69G5FAV`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(type = "string"))]
pub struct Ulid(u128);

pub(crate) const CROCKFORD: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const ULID_LEN: usize = 26;

impl Ulid {
    /// The ULID with these 128 bits.
    pub fn from_u128(value: u128) -> Self {
        Self(value)
    }

    /// The ULID's 128 bits.
    pub fn to_u128(self) -> u128 {
        self.0
    }

    fn parse(text: &[u8]) -> Option<Self> {
        let text: &[u8; ULID_LEN] = text.try_into().ok()?;
        // 26 characters hold 130 bits, so the first may use only its low 3.
        if text[0] > b'7' {
            return None;
        }
        text.iter()
            .try_fold(0u128, |value, &byte| {
                let digit = CROCKFORD.iter().position(|&c| c == byte)?;
                Some(value << 5 | digit as u128)
            })
            .map(Self)
    }
}

impl fmt::Display for Ulid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = [0; ULID_LEN];
        for (i, byte) in text.iter_mut().enumerate() {
            let shift = 5 * (ULID_LEN - 1 - i);
            *byte = CROCKFORD[(self.0 >> shift & 31) as usize];
        }
        f.write_str(std::str::from_utf8(&text).expect("Crockford base32 is ASCII"))
    }
}

string_on_the_wire!(
    Ulid,
    "a ULID: 26 uppercase Crockford base32 characters, such as 01ARZ3NDEKTSV4RRFFQ69G5FAV"
);

/// A UUIDv7 (RFC 9562), the form of every client request id.
///
/// On the wire it is lowercase hyphenated hex, such as
/// `017f22e2-79b0-7cc3-98c4-dc0c0c07398f`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(type = "string"))]
pub struct UuidV7(u128);

const UUID_LEN: usize = 36;
const UUID_HYPHENS: [usize; 4] = [8, 13, 18, 23];

impl UuidV7 {
    /// The UUIDv7 with these 128 bits, or `None` unless they carry version 7 and the
    /// RFC 9562 variant.
    pub fn from_u128(value: u128) -> Option<Self> {
        let version = value >> 76 & 0xf;
        let variant = value >> 62 & 0b11;
        (version == 7 && variant == 0b10).then_some(Self(value))
    }

    /// The UUID's 128 bits.
    pub fn to_u128(self) -> u128 {
        self.0
    }

    fn parse(text: &[u8]) -> Option<Self> {
        let text: &[u8; UUID_LEN] = text.try_into().ok()?;
        let mut value = 0u128;
        for (i, &byte) in text.iter().enumerate() {
            if UUID_HYPHENS.contains(&i) {
                if byte != b'-' {
                    return None;
                }
                continue;
            }
            let digit = match byte {
                b'0'..=b'9' => byte - b'0',
                b'a'..=b'f' => byte - b'a' + 10,
                _ => return None,
            };
            value = value << 4 | u128::from(digit);
        }
        Self::from_u128(value)
    }
}

impl fmt::Display for UuidV7 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = self.0;
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            value >> 96,
            value >> 80 & 0xffff,
            value >> 64 & 0xffff,
            value >> 48 & 0xffff,
            value & 0xffff_ffff_ffff,
        )
    }
}

string_on_the_wire!(
    UuidV7,
    "a UUIDv7 in lowercase hyphenated hex, such as 017f22e2-79b0-7cc3-98c4-dc0c0c07398f"
);

/// Parses exactly `2 * N` lowercase hex digits into `N` bytes.
fn parse_hex<const N: usize>(text: &[u8]) -> Option<[u8; N]> {
    if text.len() != 2 * N {
        return None;
    }
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let mut bytes = [0; N];
    for (byte, &[high, low]) in bytes.iter_mut().zip(text.as_chunks::<2>().0) {
        *byte = digit(high)? << 4 | digit(low)?;
    }
    Some(bytes)
}

/// Writes `bytes` as lowercase hex.
fn write_hex(bytes: &[u8], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    bytes.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
}

/// The 32 random bytes the server sends in its
/// [`ServerHello`](crate::handshake::ServerHello), fresh for every connection.
///
/// On the wire it is 64 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(type = "string"))]
pub struct Nonce([u8; Nonce::LEN]);

impl Nonce {
    /// A nonce's length in bytes.
    pub const LEN: usize = 32;

    /// The nonce with these bytes. Steady core draws them from a CSPRNG; the
    /// server session takes them as given, so that tests are deterministic.
    pub fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// The nonce's bytes.
    pub fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    fn parse(text: &[u8]) -> Option<Self> {
        parse_hex(text).map(Self)
    }
}

impl fmt::Debug for Nonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Nonce({self})")
    }
}

impl fmt::Display for Nonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(&self.0, f)
    }
}

string_on_the_wire!(Nonce, "a nonce: 64 lowercase hex digits");

/// A 32-byte Ed25519 public key identifying a Device.
///
/// On the wire it is 64 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(type = "string"))]
pub struct Ed25519PublicKey([u8; Ed25519PublicKey::LEN]);

impl Ed25519PublicKey {
    /// An Ed25519 public key's length in bytes.
    pub const LEN: usize = 32;

    /// The Ed25519 public key with these raw bytes.
    pub fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// The raw 32-byte public key.
    pub fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    /// Whether `signature` is a valid Ed25519 signature over `message` under this public key.
    pub fn verify(&self, message: &[u8], signature: &Ed25519Signature) -> bool {
        use aws_lc_rs::signature::{ED25519, VerificationAlgorithm as _};

        ED25519
            .verify_sig(&self.0, message, signature.as_bytes())
            .is_ok()
    }

    fn parse(text: &[u8]) -> Option<Self> {
        parse_hex(text).map(Self)
    }
}

impl fmt::Debug for Ed25519PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ed25519PublicKey({self})")
    }
}

impl fmt::Display for Ed25519PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(&self.0, f)
    }
}

string_on_the_wire!(
    Ed25519PublicKey,
    "an Ed25519 public key: 64 lowercase hex digits"
);

/// A 64-byte Ed25519 signature over a handshake challenge.
///
/// On the wire it is 128 lowercase hex digits.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(type = "string"))]
pub struct Ed25519Signature([u8; Ed25519Signature::LEN]);

impl Ed25519Signature {
    /// An Ed25519 signature's length in bytes.
    pub const LEN: usize = 64;

    /// The Ed25519 signature with these raw bytes.
    pub fn from_bytes(bytes: [u8; Self::LEN]) -> Self {
        Self(bytes)
    }

    /// The raw 64-byte signature.
    pub fn as_bytes(&self) -> &[u8; Self::LEN] {
        &self.0
    }

    fn parse(text: &[u8]) -> Option<Self> {
        parse_hex(text).map(Self)
    }
}

impl fmt::Debug for Ed25519Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Ed25519Signature({self})")
    }
}

impl fmt::Display for Ed25519Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(&self.0, f)
    }
}

string_on_the_wire!(
    Ed25519Signature,
    "an Ed25519 signature: 128 lowercase hex digits"
);
