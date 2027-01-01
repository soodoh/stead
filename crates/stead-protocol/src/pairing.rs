//! Pairing and Devices. A client that Steady trusts mints a one-time [`PairingCode`] with
//! [`RequestBody::PairMint`](crate::request::RequestBody::PairMint), and a new [`Device`]
//! registers its public key with it, in the [`Auth::Pair`](crate::handshake::Auth::Pair) of its
//! first [handshake](crate::handshake). From then on it uses
//! [`Auth::Device`](crate::handshake::Auth::Device).
//!
//! A code works once, for [`PAIRING_CODE_LIFETIME`], and takes at most
//! [`MAX_WRONG_PAIRING_ATTEMPTS`]. Only an attempt that names the code counts against it. One with
//! a code that Steady doesn't know counts against nothing, so nobody who can reach a Route can
//! use up the codes of others.

use std::fmt;
use std::net::Ipv6Addr;
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::handshake::ClientKind;
use crate::wire::{CROCKFORD, ParseWireValueError};
use crate::{Timestamp, Ulid};

/// How long after it was minted a pairing code works: 5 minutes.
pub const PAIRING_CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);

/// How many wrong attempts against a pairing code invalidate it.
pub const MAX_WRONG_PAIRING_ATTEMPTS: u32 = 5;

/// The longest name a Device may have, in bytes of UTF-8.
pub const MAX_DEVICE_NAME_LEN: usize = 128;

/// Serializes a value as its `Display` text, and gives it the `TryFrom<String>` that
/// `#[serde(try_from = "String")]` needs. An error says what was expected and doesn't repeat what
/// came instead, which may be a mistyped code.
macro_rules! text_on_the_wire {
    ($type:ty) => {
        impl Serialize for $type {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.collect_str(self)
            }
        }

        impl TryFrom<String> for $type {
            type Error = ParseWireValueError;

            fn try_from(text: String) -> Result<Self, Self::Error> {
                text.parse()
            }
        }
    };
}

/// A one-time code that lets a new Device pair.
///
/// On the wire it is 8 uppercase Crockford base32 characters, such as `7K3M9QXZ`. Its `Debug` form
/// doesn't give it away.
#[derive(Clone, PartialEq, Eq, Hash, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(type = "string"))]
#[serde(try_from = "String")]
pub struct PairingCode(String);

impl PairingCode {
    /// How many random bytes a code is made of.
    pub const ENTROPY_LEN: usize = 5;

    /// The number of characters in a code.
    pub const LEN: usize = 8;

    /// The code with these 40 bits. Steady core draws them from a CSPRNG.
    pub fn from_bytes(bytes: [u8; Self::ENTROPY_LEN]) -> Self {
        let bits = bytes
            .iter()
            .fold(0u64, |bits, &byte| bits << 8 | u64::from(byte));
        let digit = |i: usize| CROCKFORD[(bits >> (5 * (Self::LEN - 1 - i)) & 31) as usize];
        Self((0..Self::LEN).map(|i| char::from(digit(i))).collect())
    }

    /// The code's characters.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairingCode(…)")
    }
}

impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for PairingCode {
    type Err = ParseWireValueError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() == Self::LEN && text.bytes().all(|byte| CROCKFORD.contains(&byte)) {
            Ok(Self(text.to_owned()))
        } else {
            Err(ParseWireValueError::expected(
                "a pairing code: 8 uppercase Crockford base32 characters",
            ))
        }
    }
}

text_on_the_wire!(PairingCode);

/// What a Device is called, such as `iPhone · Safari`.
///
/// It is 1 to [`MAX_DEVICE_NAME_LEN`] bytes of UTF-8 with no control characters, and no white
/// space around it. The new Device picks it, and other clients show it, so a name must not be able
/// to drive their terminal. It having no newline also keeps
/// [`pair_auth_challenge`](crate::handshake::pair_auth_challenge) unambiguous.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(type = "string"))]
#[serde(try_from = "String")]
pub struct DeviceName(String);

impl DeviceName {
    /// The name's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for DeviceName {
    type Err = ParseWireValueError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let fits = (1..=MAX_DEVICE_NAME_LEN).contains(&text.len());
        if fits && text.trim() == text && !text.contains(char::is_control) {
            Ok(Self(text.to_owned()))
        } else {
            Err(ParseWireValueError::expected(
                "a Device name: 1 to 128 bytes with no control characters and no white space \
                 around it",
            ))
        }
    }
}

text_on_the_wire!(DeviceName);

/// The link that a new Device pairs with:
/// `https://<route-host>/pair#env=<environment-id>&code=<code>`.
///
/// The code is in the fragment, which a browser never sends, so it reaches no server's or proxy's
/// log. The client checks that the `server_hello` it gets has the link's Environment id before it
/// sends anything, with
/// [`with_pinned_environment_id`](crate::client::ClientConfig::with_pinned_environment_id).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS), ts(type = "string"))]
#[serde(try_from = "String")]
pub struct PairingLink {
    route_host: String,
    environment_id: Ulid,
    code: PairingCode,
}

impl PairingLink {
    /// The link to `route_host`, a host name or address with an optional port. An IPv6 address is
    /// in brackets. The default port, 443, is left out of the link.
    pub fn new(
        route_host: &str,
        environment_id: Ulid,
        code: PairingCode,
    ) -> Result<Self, ParseWireValueError> {
        let route_host = parse_route_host(route_host).ok_or(ParseWireValueError::expected(
            "a host with an optional port, such as steady.example.com:8443",
        ))?;
        Ok(Self {
            route_host,
            environment_id,
            code,
        })
    }

    /// The host to connect to, with its port unless that is 443.
    pub fn route_host(&self) -> &str {
        &self.route_host
    }

    /// The Environment that minted the code.
    pub fn environment_id(&self) -> Ulid {
        self.environment_id
    }

    /// The code.
    pub fn code(&self) -> &PairingCode {
        &self.code
    }
}

/// `text` without the default port, if it is a host with an optional port.
fn parse_route_host(text: &str) -> Option<String> {
    let (host, port) = if text.starts_with('[') {
        let (host, rest) = text.split_at(text.find(']')? + 1);
        host[1..host.len() - 1].parse::<Ipv6Addr>().ok()?;
        match rest {
            "" => (host, None),
            rest => (host, Some(rest.strip_prefix(':')?)),
        }
    } else {
        let (host, port) = match text.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (text, None),
        };
        let in_a_name =
            |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_');
        if host.is_empty() || !host.bytes().all(in_a_name) {
            return None;
        }
        (host, port)
    };
    let Some(port) = port else {
        return Some(host.to_owned());
    };
    if !port.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    match port.parse::<u16>().ok()? {
        0 => None,
        443 => Some(host.to_owned()),
        port => Some(format!("{host}:{port}")),
    }
}

impl fmt::Display for PairingLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            route_host,
            environment_id,
            code,
        } = self;
        write!(
            f,
            "https://{route_host}/pair#env={environment_id}&code={code}"
        )
    }
}

impl FromStr for PairingLink {
    type Err = ParseWireValueError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let parts = || {
            let (route_host, fragment) = text.strip_prefix("https://")?.split_once("/pair#")?;
            let (environment_id, code) = fragment.strip_prefix("env=")?.split_once("&code=")?;
            let link = Self::new(route_host, environment_id.parse().ok()?, code.parse().ok()?);
            // Each link has one form, so a port, say, that `new` would write otherwise is refused.
            link.ok().filter(|link| link.to_string() == text)
        };
        parts().ok_or(ParseWireValueError::expected(
            "a pairing link: https://<host>/pair#env=<environment id>&code=<code>",
        ))
    }
}

text_on_the_wire!(PairingLink);

/// What a Device may do. Every v1 Device may do everything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DeviceRole {
    /// Everything that a local client may do.
    Full,
    /// A role this build doesn't know.
    #[serde(other)]
    Unknown,
}

/// A Device that is paired with this Environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Device {
    /// The Device's id, which Steady assigned when it paired.
    pub id: Ulid,
    /// What the Device called itself when it paired.
    pub name: DeviceName,
    /// What kind of client paired.
    pub client_kind: ClientKind,
    /// What the Device may do.
    pub role: DeviceRole,
    /// When it paired.
    pub paired_at: Timestamp,
    /// When it was last connected, as far as Steady has recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<Timestamp>,
    /// The Route it was last connected through, as Steady saw it, such as the host and port it
    /// asked for. It is for people, and has no fixed form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_route: Option<String>,
    /// Whether this Device has an active Web Push subscription.
    #[serde(default)]
    pub push_enabled: bool,
}

/// A pairing code that a new Device can still pair with. The code itself isn't in it: Steady tells
/// it only to the client that mints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct OutstandingPairingCode {
    /// The id that names the code without giving it away.
    pub id: Ulid,
    /// When it was minted.
    pub minted_at: Timestamp,
    /// When it stops working.
    pub expires_at: Timestamp,
}

/// Names a pairing code to revoke.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PairingCodeRef {
    /// By its id, as for one from a [list](crate::request::ResponseBody::DevicesList).
    Id {
        /// The [`OutstandingPairingCode::id`].
        id: Ulid,
    },
    /// By the code itself.
    Code {
        /// The code.
        code: PairingCode,
    },
}
