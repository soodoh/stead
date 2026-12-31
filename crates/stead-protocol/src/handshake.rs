//! The handshake's messages. The server speaks first, so the client can pin the Environment
//! id before it proves anything:
//!
//! 1. the server sends a [`ServerHello`];
//! 2. the client answers with a [`Hello`];
//! 3. the server sends [`ControlFrame::Welcome`](crate::ControlFrame::Welcome), or
//!    [`ControlFrame::Rejected`](crate::ControlFrame::Rejected) with a [`RejectReason`].
//!
//! While the protocol major is 0, the two builds must match exactly. Capability flags
//! play no part in that. One can opt a client into frames that it wouldn't get otherwise, as
//! [`CLICKS_CAPABILITY`](crate::notification::CLICKS_CAPABILITY) does.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use aws_lc_rs::encoding::AsBigEndian;
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair as _};
use serde::{Deserialize, Serialize};

use crate::pairing::{DeviceName, PairingCode};
use crate::{Ed25519PublicKey, Ed25519Signature, Nonce, Ulid};

/// The protocol major this build speaks. It stays 0 until the v1 release.
pub const PROTOCOL_MAJOR: u32 = 0;

/// The domain-separation protocol tag prefixed to every [`device_auth_challenge`].
pub const DEVICE_AUTH_DOMAIN: &str = "stead-device-auth-v1";

/// The fixed, domain-separated byte string a paired Device signs for [`Auth::Device`]:
/// `stead-device-auth-v1\n<environment_id>\n<nonce>\n<device_id>`.
///
/// Every field is in its canonical fixed-length ASCII wire form (26-character ULIDs and a
/// 64-character lowercase hex nonce), separated by `\n`, so the encoding is unambiguous and
/// independent of any transport URL or scheme.
pub fn device_auth_challenge(environment_id: Ulid, nonce: &Nonce, device_id: Ulid) -> Vec<u8> {
    format!("{DEVICE_AUTH_DOMAIN}\n{environment_id}\n{nonce}\n{device_id}").into_bytes()
}

/// The domain-separation protocol tag prefixed to every [`pair_auth_challenge`]. It isn't
/// [`DEVICE_AUTH_DOMAIN`], so neither proof can stand in for the other.
pub const PAIR_AUTH_DOMAIN: &str = "stead-pair-auth-v1";

/// The fixed, domain-separated byte string a new Device signs for [`Auth::Pair`], to prove that it
/// holds the private key of `public_key`:
/// `stead-pair-auth-v1\n<environment_id>\n<nonce>\n<code>\n<public_key>\n<device_name>`.
///
/// Every field but the last has a fixed length, in its canonical ASCII wire form, and the last, the
/// [`DeviceName`] in UTF-8, has no newline, so the encoding is unambiguous.
pub fn pair_auth_challenge(
    environment_id: Ulid,
    nonce: &Nonce,
    code: &PairingCode,
    public_key: &Ed25519PublicKey,
    device_name: &DeviceName,
) -> Vec<u8> {
    format!("{PAIR_AUTH_DOMAIN}\n{environment_id}\n{nonce}\n{code}\n{public_key}\n{device_name}")
        .into_bytes()
}

/// Something that holds a Device's Ed25519 private key and can sign handshake challenges.
///
/// Implementing this trait lets a client plug in either an in-memory [`Ed25519SigningKey`] loaded
/// from disk or a platform keystore whose private key never leaves the OS.
pub trait DeviceSigner: fmt::Debug + Send + Sync {
    /// The Device's Ed25519 public key.
    fn public_key(&self) -> Ed25519PublicKey;

    /// Signs `message` with the Device's Ed25519 private key.
    fn sign(&self, message: &[u8]) -> Ed25519Signature;
}

impl<T: DeviceSigner + ?Sized> DeviceSigner for Arc<T> {
    fn public_key(&self) -> Ed25519PublicKey {
        (**self).public_key()
    }

    fn sign(&self, message: &[u8]) -> Ed25519Signature {
        (**self).sign(message)
    }
}

/// An Ed25519 signing key pair for a Device.
///
/// Its `Debug` output prints only the public key and never reveals the private seed.
#[derive(Clone)]
pub struct Ed25519SigningKey {
    key_pair: Ed25519KeyPair,
}

impl Ed25519SigningKey {
    /// A raw Ed25519 private key seed's length in bytes.
    pub const SEED_LEN: usize = 32;

    /// Generates a fresh Ed25519 key pair from the OS CSPRNG.
    pub fn generate() -> Self {
        let key_pair = Ed25519KeyPair::generate().expect("AWS-LC Ed25519 key generation succeeds");
        Self { key_pair }
    }

    /// Reconstructs an Ed25519 key pair from its raw 32-byte private seed.
    pub fn from_seed(seed: [u8; Self::SEED_LEN]) -> Self {
        let key_pair = Ed25519KeyPair::from_seed_unchecked(&seed)
            .expect("a 32-byte Ed25519 seed is always valid");
        Self { key_pair }
    }

    /// Exports the raw 32-byte private seed for persisting in a private key store.
    pub fn seed_bytes(&self) -> [u8; Self::SEED_LEN] {
        let seed = self
            .key_pair
            .seed()
            .expect("Ed25519 key pair exposes its seed");
        let bytes = seed
            .as_be_bytes()
            .expect("Ed25519 seed serializes as big-endian bytes");
        bytes
            .as_ref()
            .try_into()
            .expect("an Ed25519 seed is 32 bytes")
    }

    /// The Ed25519 public key corresponding to this signing key.
    pub fn public_key(&self) -> Ed25519PublicKey {
        let bytes: [u8; Ed25519PublicKey::LEN] = self
            .key_pair
            .public_key()
            .as_ref()
            .try_into()
            .expect("an Ed25519 public key is 32 bytes");
        Ed25519PublicKey::from_bytes(bytes)
    }

    /// Produces a deterministic Ed25519 signature over `message`.
    pub fn sign(&self, message: &[u8]) -> Ed25519Signature {
        let sig = self.key_pair.sign(message);
        let bytes: [u8; Ed25519Signature::LEN] = sig
            .as_ref()
            .try_into()
            .expect("an Ed25519 signature is 64 bytes");
        Ed25519Signature::from_bytes(bytes)
    }

    /// Signs the [`device_auth_challenge`] for `environment_id`, `nonce` and `device_id`.
    pub fn sign_device_auth(
        &self,
        environment_id: Ulid,
        nonce: &Nonce,
        device_id: Ulid,
    ) -> Ed25519Signature {
        self.sign(&device_auth_challenge(environment_id, nonce, device_id))
    }
}

impl fmt::Debug for Ed25519SigningKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ed25519SigningKey")
            .field("public_key", &self.public_key())
            .finish()
    }
}

impl DeviceSigner for Ed25519SigningKey {
    fn public_key(&self) -> Ed25519PublicKey {
        self.public_key()
    }

    fn sign(&self, message: &[u8]) -> Ed25519Signature {
        self.sign(message)
    }
}

/// Capability flags, sorted so that equal sets encode to equal bytes.
pub type Capabilities = BTreeSet<String>;

/// The build of a `stead` or Steady binary: the workspace version and the git commit it
/// was built from. While the protocol major is 0, a client and Steady talk only when
/// their builds are equal.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Build {
    /// The workspace version, such as `0.1.0`.
    pub version: String,
    /// The full git commit sha.
    pub git_sha: String,
}

/// The server's first frame.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ServerHello {
    /// The protocol major the server speaks.
    pub protocol_major: u32,
    /// The server's build.
    pub build: Build,
    /// The Environment the server belongs to, which the client pins.
    pub environment_id: Ulid,
    /// The server's capability flags.
    pub capabilities: Capabilities,
    /// A fresh nonce for this connection, which network auth signs.
    pub nonce: Nonce,
}

/// The client's first frame, the answer to [`ServerHello`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Hello {
    /// The protocol major the client speaks.
    pub protocol_major: u32,
    /// The client's build.
    pub build: Build,
    /// The client's capability flags.
    pub capabilities: Capabilities,
    /// What kind of client this is.
    pub client_kind: ClientKind,
    /// How the client proves who it is.
    pub auth: Auth,
}

/// What kind of client sent a [`Hello`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    /// The `stead` terminal client.
    Stead,
    /// The web UI.
    Web,
    /// Anything else, including a kind this build doesn't know, so that a client of a
    /// newer build still decodes and is told about the build mismatch.
    #[serde(other)]
    Other,
}

/// The auth block of a [`Hello`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Auth {
    /// For the Unix socket and SSH: the listener has already checked the peer's uid, so
    /// the client proves nothing more. It isn't allowed over `/ws`.
    Local,
    /// A paired Device proves its Ed25519 key by signing [`device_auth_challenge`] for this
    /// Environment, connection nonce and Device id.
    Device {
        /// The Device's id, assigned when it paired with this Environment.
        device_id: Ulid,
        /// The Ed25519 signature over [`device_auth_challenge`].
        signature: Ed25519Signature,
    },
    /// A new Device [pairs](crate::pairing) with a one-time code, and proves that it holds the
    /// private key of the public key it registers by signing [`pair_auth_challenge`]. The
    /// `welcome` that answers it carries the new Device's id.
    // Boxed, so that not every frame is as large as this one.
    Pair(Box<PairAuth>),
    /// An auth block of a kind this build doesn't know, such as one from a newer build.
    /// It never authenticates, but it still decodes, so a client of another build is told
    /// about the build mismatch rather than failing to parse.
    #[serde(other)]
    Unsupported,
}

/// What a new Device sends to pair, in [`Auth::Pair`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct PairAuth {
    /// The code, which a client that Steady trusts has minted.
    pub code: PairingCode,
    /// The new Device's Ed25519 public key.
    pub public_key: Ed25519PublicKey,
    /// What to call the new Device.
    pub device_name: DeviceName,
    /// The Ed25519 signature over [`pair_auth_challenge`].
    pub signature: Ed25519Signature,
}

/// Why the server refused a [`Hello`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RejectReason {
    /// The client speaks another protocol major.
    MajorMismatch,
    /// The protocol major is 0 and the two builds differ.
    BuildMismatch {
        /// The server's build.
        server_build: Build,
        /// Which side to upgrade so the builds match.
        upgrade: Upgrade,
    },
    /// The auth block didn't prove who the client is.
    AuthFailed,
    /// The Device was paired with this Environment and has since been revoked.
    DeviceRevoked,
    /// The code of an [`Auth::Pair`] can't be used to pair: Steady didn't mint it, or it has
    /// expired, or was used, revoked or [invalidated](crate::pairing::MAX_WRONG_PAIRING_ATTEMPTS).
    /// A trusted client has to mint a new one.
    PairingCodeInvalid,
    /// The client sent [`Auth::Local`] over a connection that isn't local, such as `/ws`.
    LocalAuthNotAllowed,
}

/// Which side of a build mismatch to upgrade.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Upgrade {
    /// The client has the older version.
    Client,
    /// The server has the older version.
    Server,
    /// Nothing says which build is newer: they share a version (two commits of a dev
    /// build), or a version isn't `MAJOR.MINOR.PATCH[-PRERELEASE]`. Either side can move
    /// to the other's build.
    Either,
}

impl Upgrade {
    /// The side to upgrade when `client` and `server` differ: the one whose version has
    /// the lower semver precedence.
    pub fn between(client: &Build, server: &Build) -> Self {
        match (
            Version::parse(&client.version),
            Version::parse(&server.version),
        ) {
            (Some(client), Some(server)) => match client.cmp(&server) {
                Ordering::Less => Self::Client,
                Ordering::Greater => Self::Server,
                Ordering::Equal => Self::Either,
            },
            _ => Self::Either,
        }
    }
}

/// A `MAJOR.MINOR.PATCH[-PRERELEASE][+BUILD]` version, ordered by semver precedence.
#[derive(PartialEq, Eq)]
struct Version<'a> {
    numbers: [u64; 3],
    prerelease: Option<&'a str>,
}

impl<'a> Version<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let text = text.split_once('+').map_or(text, |(version, _)| version);
        let (core, prerelease) = match text.split_once('-') {
            Some((core, prerelease)) => (core, Some(prerelease)),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let mut numbers = [0; 3];
        for number in &mut numbers {
            *number = parse_number(parts.next()?)?;
        }
        let prerelease_ok = prerelease.is_none_or(|prerelease| {
            prerelease.split('.').all(|identifier| {
                !identifier.is_empty()
                    && identifier
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        });
        (parts.next().is_none() && prerelease_ok).then_some(Self {
            numbers,
            prerelease,
        })
    }
}

fn parse_number(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

impl Ord for Version<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.numbers.cmp(&other.numbers).then_with(|| {
            match (self.prerelease, other.prerelease) {
                (None, None) => Ordering::Equal,
                // A release ranks above its prereleases.
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(ours), Some(theirs)) => {
                    let ours = ours.split('.').map(Identifier::new);
                    let theirs = theirs.split('.').map(Identifier::new);
                    ours.cmp(theirs)
                }
            }
        })
    }
}

impl PartialOrd for Version<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// One dot-separated prerelease identifier. Numeric identifiers compare numerically and
/// rank below alphanumeric ones, which compare in ASCII order.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Identifier<'a> {
    Numeric(u64),
    Alphanumeric(&'a str),
}

impl<'a> Identifier<'a> {
    fn new(text: &'a str) -> Self {
        parse_number(text).map_or(Self::Alphanumeric(text), Self::Numeric)
    }
}
