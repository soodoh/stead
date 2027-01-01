//! Versioned link frames exchanged between Steady and `steady mcp` over the holder link relay.
//!
//! The holder transports every link frame as opaque bytes. Each frame is a JSON object carrying a
//! `version` field (`LINK_FRAME_VERSION`) and a snake_case `type` tag:
//!
//! - From `steady mcp` to Steady ([`ShimMessage`]):
//!   - `tools_call`: carries a `deadline` ([`Timestamp`]) and the MCP JSON-RPC `tools/call`
//!     `request` unchanged.
//!   - `tools_listed`: reports that the Harness requested `tools/list` from `steady mcp`.
//! - From Steady to `steady mcp` ([`ServerMessage`]):
//!   - `tools_cache`: carries the MCP `initialize` and `tools/list` results for the Thread.
//!   - `tools_call_response`: carries the MCP JSON-RPC `tools/call` `response` unchanged.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use stead_protocol::Timestamp;

/// Current version of the Steady <-> `steady mcp` link-frame envelope.
pub const LINK_FRAME_VERSION: u32 = 1;

/// A frame sent from `steady mcp` to Steady through the holder link relay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ShimMessage {
    /// A forwarded MCP JSON-RPC `tools/call` request with its deadline.
    ToolsCall {
        /// Moment at or after which Steady must not start this call.
        deadline: Timestamp,
        /// The raw MCP JSON-RPC 2.0 `tools/call` request, unchanged.
        request: Value,
    },
    /// Notification that the Harness requested `tools/list` from `steady mcp`.
    ToolsListed,
}

/// A frame sent from Steady to `steady mcp` through the holder link relay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// Cached `initialize` and `tools/list` results served locally by `steady mcp`.
    ToolsCache {
        /// The MCP `initialize` `result` object.
        initialize: Value,
        /// The MCP `tools/list` `result` object.
        tools_list: Value,
    },
    /// A forwarded MCP JSON-RPC `tools/call` response, unchanged.
    ToolsCallResponse {
        /// The raw MCP JSON-RPC 2.0 response object, unchanged.
        response: Value,
    },
}

/// Why decoding or encoding a link frame failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkFrameError {
    /// The bytes are not valid JSON.
    InvalidJson(String),
    /// The envelope is missing its numeric `version` field.
    MissingVersion,
    /// The envelope's `version` is not [`LINK_FRAME_VERSION`].
    UnsupportedVersion {
        /// The version present on the wire.
        found: u64,
        /// The version this build speaks.
        expected: u32,
    },
    /// The frame's body does not match the expected schema.
    InvalidFrame(String),
}

impl fmt::Display for LinkFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(err) => write!(f, "link frame is not valid JSON: {err}"),
            Self::MissingVersion => f.write_str("link frame is missing a numeric `version` field"),
            Self::UnsupportedVersion { found, expected } => write!(
                f,
                "link frame version {found} is unsupported (expected {expected})"
            ),
            Self::InvalidFrame(err) => write!(f, "link frame is invalid: {err}"),
        }
    }
}

impl std::error::Error for LinkFrameError {}

#[derive(Serialize)]
struct OutgoingEnvelope<'a, T> {
    version: u32,
    #[serde(flatten)]
    body: &'a T,
}

/// Encodes a [`ShimMessage`] into versioned link-frame bytes.
pub fn encode_shim_frame(message: &ShimMessage) -> Result<Vec<u8>, LinkFrameError> {
    encode_versioned(message)
}

/// Decodes versioned link-frame bytes into a [`ShimMessage`].
pub fn decode_shim_frame(bytes: &[u8]) -> Result<ShimMessage, LinkFrameError> {
    decode_versioned(bytes)
}

/// Encodes a [`ServerMessage`] into versioned link-frame bytes.
pub fn encode_server_frame(message: &ServerMessage) -> Result<Vec<u8>, LinkFrameError> {
    encode_versioned(message)
}

/// Decodes versioned link-frame bytes into a [`ServerMessage`].
pub fn decode_server_frame(bytes: &[u8]) -> Result<ServerMessage, LinkFrameError> {
    decode_versioned(bytes)
}

fn encode_versioned<T: Serialize>(message: &T) -> Result<Vec<u8>, LinkFrameError> {
    serde_json::to_vec(&OutgoingEnvelope {
        version: LINK_FRAME_VERSION,
        body: message,
    })
    .map_err(|err| LinkFrameError::InvalidFrame(err.to_string()))
}

fn decode_versioned<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, LinkFrameError> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|err| LinkFrameError::InvalidJson(err.to_string()))?;
    let version = value
        .get("version")
        .and_then(Value::as_u64)
        .ok_or(LinkFrameError::MissingVersion)?;
    if version != u64::from(LINK_FRAME_VERSION) {
        return Err(LinkFrameError::UnsupportedVersion {
            found: version,
            expected: LINK_FRAME_VERSION,
        });
    }
    serde_json::from_value(value).map_err(|err| LinkFrameError::InvalidFrame(err.to_string()))
}
