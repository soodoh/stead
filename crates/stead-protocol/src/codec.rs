//! Bytes to [`Frame`]s and back, for both framings, so every transport shares one codec.
//!
//! - [`length_prefixed`] is for byte streams: the Unix socket and SSH stdio.
//! - [`websocket`] is for `/ws`, one frame per WebSocket message.
//!
//! No frame may be longer than [`MAX_FRAME_LEN`]. A peer that breaks a rule here gets a
//! [`ProtocolError`], and the connection closes with its reason.

use std::fmt;
use std::io;

use serde::Serialize;

use crate::ControlFrame;

pub mod length_prefixed;
pub mod websocket;

/// The largest frame either framing carries: 16 MiB.
///
/// A length-prefixed frame's length field counts its kind byte and payload, and may not
/// exceed this. A WebSocket message, text or binary, may not be longer than this either.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// The u32 stream id that starts every binary stream frame.
const STREAM_ID_LEN: usize = 4;

/// The most bytes one binary stream frame carries in either framing: what [`MAX_FRAME_LEN`]
/// leaves after the length-prefixed framing's kind byte and the stream id.
pub const MAX_STREAM_BYTES: usize = MAX_FRAME_LEN - 1 - STREAM_ID_LEN;

/// One protocol frame, whichever framing carried it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    /// A JSON control frame.
    Control(ControlFrame),
    /// A binary stream frame: raw bytes for one stream, such as a Terminal's output.
    Stream {
        /// The subscription id the client picked for the stream.
        stream_id: u32,
        /// The stream's bytes, passed through untouched.
        bytes: Vec<u8>,
    },
}

impl Frame {
    /// The binary stream frames that carry `bytes`, with at most `max` bytes in each, and
    /// never more than [`MAX_STREAM_BYTES`]. No bytes need no frame.
    pub(crate) fn stream(stream_id: u32, bytes: &[u8], max: usize) -> impl Iterator<Item = Self> {
        bytes
            .chunks(max.clamp(1, MAX_STREAM_BYTES))
            .map(move |bytes| Self::Stream {
                stream_id,
                bytes: bytes.to_vec(),
            })
    }

    /// How many bytes the frame takes in the length-prefixed framing, after its length field.
    /// This is what [`MAX_FRAME_LEN`] limits, and a WebSocket message is one byte shorter.
    pub(crate) fn encoded_len(&self) -> usize {
        1 + match self {
            Self::Control(frame) => json_len(frame),
            Self::Stream { bytes, .. } => STREAM_ID_LEN + bytes.len(),
        }
    }
}

/// How many bytes `value` takes as JSON.
pub(crate) fn json_len(value: &impl Serialize) -> usize {
    struct Counter(usize);

    impl io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).expect("a protocol value always serializes");
    counter.0
}

/// Whether `value` serializes to more than `limit` bytes of JSON, stopping once it does.
pub(crate) fn json_exceeds(value: &impl Serialize, limit: usize) -> bool {
    struct BoundedCounter {
        len: usize,
        limit: usize,
    }

    impl io::Write for BoundedCounter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.len = self.len.saturating_add(bytes.len());
            if self.len > self.limit {
                return Err(io::Error::other("limit exceeded"));
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut counter = BoundedCounter { len: 0, limit };
    match serde_json::to_writer(&mut counter, value) {
        Ok(()) => false,
        Err(err) => {
            assert!(err.is_io(), "a protocol value always serializes: {err}");
            true
        }
    }
}

/// A frame broke the protocol. The connection can't continue, and it closes with
/// [`reason`](ProtocolError::reason), for example in a [`ControlFrame::ProtocolError`]
/// from [`closing_frame`](ProtocolError::closing_frame).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    /// The frame is longer than [`MAX_FRAME_LEN`].
    FrameTooLarge {
        /// The frame's length in bytes.
        len: usize,
    },
    /// A length-prefixed frame has a length of 0, so it has no kind byte.
    EmptyFrame,
    /// A length-prefixed frame has a kind other than 0 (control) or 1 (stream).
    UnknownKind {
        /// The kind byte.
        kind: u8,
    },
    /// A binary stream frame is too short to hold its 4-byte stream id.
    MissingStreamId {
        /// The stream frame's length in bytes.
        len: usize,
    },
    /// A control frame isn't a valid JSON control frame.
    InvalidControlFrame {
        /// What was wrong with it.
        detail: String,
    },
}

impl ProtocolError {
    /// The reason the connection closes, for people rather than programs.
    pub fn reason(&self) -> String {
        self.to_string()
    }

    /// The control frame to send before closing the connection.
    pub fn closing_frame(&self) -> ControlFrame {
        ControlFrame::ProtocolError {
            reason: self.reason(),
        }
    }
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge { len } => write!(
                f,
                "frame of {len} bytes is over the {MAX_FRAME_LEN}-byte (16 MiB) limit"
            ),
            Self::EmptyFrame => f.write_str("frame of length 0 has no kind byte"),
            Self::UnknownKind { kind } => write!(f, "frame kind {kind} is unknown"),
            Self::MissingStreamId { len } => write!(
                f,
                "stream frame of {len} bytes is too short for its {STREAM_ID_LEN}-byte stream id"
            ),
            Self::InvalidControlFrame { detail } => write!(f, "invalid control frame: {detail}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

fn check_len(len: usize) -> Result<(), ProtocolError> {
    if len > MAX_FRAME_LEN {
        Err(ProtocolError::FrameTooLarge { len })
    } else {
        Ok(())
    }
}

fn encode_control(frame: &ControlFrame) -> Vec<u8> {
    serde_json::to_vec(frame).expect("a control frame always serializes")
}

fn decode_control(json: &[u8]) -> Result<ControlFrame, ProtocolError> {
    serde_json::from_slice(json).map_err(|err| ProtocolError::InvalidControlFrame {
        detail: err.to_string(),
    })
}

fn encode_stream(stream_id: u32, bytes: &[u8], out: &mut Vec<u8>) {
    out.reserve(STREAM_ID_LEN + bytes.len());
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(bytes);
}

fn decode_stream(payload: &[u8]) -> Result<Frame, ProtocolError> {
    let Some((id, bytes)) = payload.split_first_chunk::<STREAM_ID_LEN>() else {
        return Err(ProtocolError::MissingStreamId { len: payload.len() });
    };
    Ok(Frame::Stream {
        stream_id: u32::from_be_bytes(*id),
        bytes: bytes.to_vec(),
    })
}
