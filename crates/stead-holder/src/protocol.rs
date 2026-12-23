//! Holder protocol v0: the messages Steady and link shims exchange with a holder over its
//! Unix socket, and their framing.
//!
//! The protocol is versioned apart from the [spool](crate::spool) format. Until the end of
//! M2 a new version may break v0. From then on, v0 changes only additively.
//!
//! # Framing
//!
//! Each frame is a u32 big-endian length, then a u8 message tag, then the message's body.
//! The length counts the tag and the body, and may not exceed [`MAX_FRAME_LEN`]. All
//! integers are big-endian. A body field marked "the rest" runs to the end of the frame.
//! Every other body must end exactly where its last field does, except the handshake's.
//!
//! A peer refuses a tag it doesn't know. Peers learn each other's version in the
//! handshake, and a newer peer speaks only what the older one's version has, so new
//! messages never reach a peer that can't decode them.
//!
//! # Handshake
//!
//! The connecting peer sends [`ClientMessage::Hello`] with its protocol version and
//! [`Role`]. The holder answers [`HolderMessage::Welcome`], or
//! [`HolderMessage::Rejected`] and closes. Those three messages keep their tags and start
//! with the protocol version in every version, and decode whatever bytes a later version
//! appends to them and whatever role it adds, so peers always learn each other's version,
//! even when they can't talk.
//!
//! # Messages
//!
//! From Steady or a link shim to the holder ([`ClientMessage`]):
//!
//! | Tag | Message | Body |
//! |---|---|---|
//! | 0 | `Hello` | protocol version (u32), role (u8: `0` Steady, `1` link shim) |
//! | 1 | `ReadFrom` | cursor (u64) |
//! | 2 | `Acknowledge` | seq (u64) |
//! | 3 | `WriteInput` | command id length (u32), command id (UTF-8), input bytes (the rest) |
//! | 4 | `Signal` | signal (u8: `1` interrupt, `2` terminate, `3` kill, `4` hangup) |
//! | 5 | `LinkFrame` | the frame (the rest) |
//! | 6 | `LinkReply` | link id (u64), the frame (the rest) |
//!
//! From the holder ([`HolderMessage`]):
//!
//! | Tag | Message | Body |
//! |---|---|---|
//! | 0 | `Welcome` | protocol version (u32) |
//! | 1 | `Rejected` | protocol version (u32), reason (UTF-8, the rest) |
//! | 2 | `Record` | seq (u64), the spool record's kind (u8), its payload (the rest) |
//! | 3 | `CursorOutOfRange` | cursor (u64), acknowledged seq (u64), last seq (u64) |
//! | 4 | `LinkQueued` | empty |
//! | 5 | `LinkReply` | the frame (the rest) |
//!
//! A `Record` carries a spool record with the spool's own kinds and payloads.
//!
//! # Roles
//!
//! Steady sends `ReadFrom`, `Acknowledge`, `WriteInput`, `Signal` and `LinkReply`. A link
//! shim sends only `LinkFrame`. The holder closes a connection that sends anything else.
//! Any number of link shims may be connected beside Steady.
//!
//! # Link relay
//!
//! A link frame is opaque: the holder never looks into it. The holder spools each frame a
//! shim sends, under the id of the shim's connection, and only then answers `LinkQueued`,
//! one for each frame and in order. Steady reads the frame as a `Record` like any other, so
//! one sent while Steady is away waits in the spool. Steady answers with a `LinkReply`,
//! which the holder passes to that shim as a `LinkReply`. A reply can reach a shim before
//! the `LinkQueued` of a frame it just sent. Replies are never spooled: one to a shim that
//! has disconnected is dropped, and a shim that falls too far behind in reading them is
//! disconnected, so that it can't stall Steady.
//!
//! The holder closes a link shim's connection, without `LinkQueued`, when it can't queue a
//! frame: one over [`MAX_LINK_FRAME_LEN`](crate::spool::MAX_LINK_FRAME_LEN) bytes, or one
//! that arrives after the child's exit is spooled.
//!
//! Steady sends `LinkReply` only for a link that a record named, so it never reaches a
//! holder that predates the relay.

use std::fmt;
use std::marker::PhantomData;

use crate::spool::{CommandId, LinkId, Record, Seq, SpooledRecord};

/// The holder protocol version this build speaks.
pub const PROTOCOL_VERSION: u32 = 0;

/// The largest frame the protocol carries: 16 MiB, counting the tag and the body.
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// The u32 length that starts every frame.
const LEN_PREFIX_LEN: usize = 4;

/// Who opened a connection to a holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// Steady. A holder keeps one Steady connection, and a newer one replaces it.
    Steady,
    /// A link shim, such as `steady hook`, whose frames the holder relays (M2).
    LinkShim,
    /// A role this build doesn't know, which a holder rejects.
    Unknown(u8),
}

/// A signal Steady asks the holder to send its child.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Signal {
    /// `SIGINT`.
    Interrupt,
    /// `SIGTERM`.
    Terminate,
    /// `SIGKILL`.
    Kill,
    /// `SIGHUP`.
    Hangup,
}

/// A message to a holder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientMessage {
    /// The connection's first message.
    Hello {
        /// The protocol version the sender speaks.
        protocol_version: u32,
        /// Who the sender is.
        role: Role,
    },
    /// Streams the spool's records after `cursor` as [`HolderMessage::Record`]s, then every
    /// new record as the holder spools it.
    ReadFrom {
        /// The last seq Steady has, or 0 for none.
        cursor: Seq,
    },
    /// Steady committed every record up to `seq`, so the holder may remove them.
    Acknowledge {
        /// The last seq Steady committed.
        seq: Seq,
    },
    /// Input to write to the child once, however often it is sent.
    WriteInput {
        /// Steady's id for the command the input belongs to.
        command_id: CommandId,
        /// The bytes to write to the child's stdin.
        bytes: Vec<u8>,
    },
    /// Sends the child a signal.
    Signal {
        /// The signal to send.
        signal: Signal,
    },
    /// A link shim's frame for Steady.
    LinkFrame {
        /// The frame.
        bytes: Vec<u8>,
    },
    /// Steady's frame for one link shim.
    LinkReply {
        /// The link a [`Record::LinkFrame`] named.
        link: LinkId,
        /// The frame.
        bytes: Vec<u8>,
    },
}

/// A message from a holder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HolderMessage {
    /// The holder accepted the [`ClientMessage::Hello`].
    Welcome {
        /// The protocol version the holder speaks.
        protocol_version: u32,
    },
    /// The holder refused the [`ClientMessage::Hello`], and closes the connection.
    Rejected {
        /// The protocol version the holder speaks.
        protocol_version: u32,
        /// Why, for people rather than programs.
        reason: String,
    },
    /// One spool record.
    Record(SpooledRecord),
    /// The cursor of a [`ClientMessage::ReadFrom`] is outside the spool.
    CursorOutOfRange {
        /// The cursor asked for.
        cursor: Seq,
        /// The spool's acknowledged seq: the earliest cursor it can read from.
        acknowledged: Seq,
        /// The spool's last seq: the latest cursor it can read from.
        last: Seq,
    },
    /// The holder spooled a link shim's [`ClientMessage::LinkFrame`].
    LinkQueued,
    /// Steady's [`ClientMessage::LinkReply`], passed on to the link shim it names.
    LinkReply {
        /// The frame.
        bytes: Vec<u8>,
    },
}

/// A frame broke the protocol. The connection can't continue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    /// The frame is longer than [`MAX_FRAME_LEN`].
    FrameTooLarge {
        /// The frame's length in bytes.
        len: usize,
    },
    /// The frame has a length of 0, so it has no tag.
    EmptyFrame,
    /// The frame's tag names no message.
    UnknownMessage {
        /// The tag.
        tag: u8,
    },
    /// The frame's body doesn't fit its message.
    Malformed {
        /// The message's tag.
        tag: u8,
        /// What is wrong with it.
        detail: String,
    },
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge { len } => write!(
                f,
                "frame of {len} bytes is over the {MAX_FRAME_LEN}-byte (16 MiB) limit"
            ),
            Self::EmptyFrame => f.write_str("frame of length 0 has no tag"),
            Self::UnknownMessage { tag } => write!(f, "message tag {tag} is unknown"),
            Self::Malformed { tag, detail } => {
                write!(f, "message with tag {tag} is malformed: {detail}")
            }
        }
    }
}

impl std::error::Error for ProtocolError {}

/// A holder protocol message, in either direction.
pub trait Message: sealed::Wire {}

impl Message for ClientMessage {}
impl Message for HolderMessage {}

mod sealed {
    use super::ProtocolError;

    pub trait Wire: Sized {
        /// Appends the message's tag and body to `out`.
        fn encode_into(&self, out: &mut Vec<u8>);
        /// Decodes a message from its tag and body.
        fn decode(tag: u8, body: &[u8]) -> Result<Self, ProtocolError>;
    }
}

const HELLO: u8 = 0;
const READ_FROM: u8 = 1;
const ACKNOWLEDGE: u8 = 2;
const WRITE_INPUT: u8 = 3;
const SIGNAL: u8 = 4;
const LINK_FRAME: u8 = 5;
const LINK_REPLY: u8 = 6;

const WELCOME: u8 = 0;
const REJECTED: u8 = 1;
const RECORD: u8 = 2;
const CURSOR_OUT_OF_RANGE: u8 = 3;
const LINK_QUEUED: u8 = 4;
const RELAYED_REPLY: u8 = 5;

impl HolderMessage {
    /// The wire tag byte for this message variant.
    pub(crate) fn tag(&self) -> u8 {
        match self {
            Self::Welcome { .. } => WELCOME,
            Self::Rejected { .. } => REJECTED,
            Self::Record(_) => RECORD,
            Self::CursorOutOfRange { .. } => CURSOR_OUT_OF_RANGE,
            Self::LinkQueued => LINK_QUEUED,
            Self::LinkReply { .. } => RELAYED_REPLY,
        }
    }
}

impl Role {
    fn to_byte(self) -> u8 {
        match self {
            Self::Steady => 0,
            Self::LinkShim => 1,
            Self::Unknown(byte) => byte,
        }
    }

    fn from_byte(byte: u8) -> Self {
        match byte {
            0 => Self::Steady,
            1 => Self::LinkShim,
            byte => Self::Unknown(byte),
        }
    }
}

impl Signal {
    fn to_byte(self) -> u8 {
        match self {
            Self::Interrupt => 1,
            Self::Terminate => 2,
            Self::Kill => 3,
            Self::Hangup => 4,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Interrupt),
            2 => Some(Self::Terminate),
            3 => Some(Self::Kill),
            4 => Some(Self::Hangup),
            _ => None,
        }
    }
}

impl sealed::Wire for ClientMessage {
    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Hello {
                protocol_version,
                role,
            } => {
                out.push(HELLO);
                out.extend_from_slice(&protocol_version.to_be_bytes());
                out.push(role.to_byte());
            }
            Self::ReadFrom { cursor } => {
                out.push(READ_FROM);
                out.extend_from_slice(&cursor.to_be_bytes());
            }
            Self::Acknowledge { seq } => {
                out.push(ACKNOWLEDGE);
                out.extend_from_slice(&seq.to_be_bytes());
            }
            Self::WriteInput { command_id, bytes } => {
                out.push(WRITE_INPUT);
                let id = command_id.as_str().as_bytes();
                // An id over u32::MAX bytes makes the frame too large, which encode refuses.
                let id_len = u32::try_from(id.len()).unwrap_or(u32::MAX);
                out.extend_from_slice(&id_len.to_be_bytes());
                out.extend_from_slice(id);
                out.extend_from_slice(bytes);
            }
            Self::Signal { signal } => {
                out.push(SIGNAL);
                out.push(signal.to_byte());
            }
            Self::LinkFrame { bytes } => {
                out.push(LINK_FRAME);
                out.extend_from_slice(bytes);
            }
            Self::LinkReply { link, bytes } => {
                out.push(LINK_REPLY);
                out.extend_from_slice(&link.to_be_bytes());
                out.extend_from_slice(bytes);
            }
        }
    }

    fn decode(tag: u8, body: &[u8]) -> Result<Self, ProtocolError> {
        let mut body = Body { tag, rest: body };
        let message = match tag {
            // A handshake message ignores what a later version appends to it.
            HELLO => {
                return Ok(Self::Hello {
                    protocol_version: body.u32()?,
                    role: Role::from_byte(body.u8()?),
                });
            }
            READ_FROM => Self::ReadFrom {
                cursor: body.u64()?,
            },
            ACKNOWLEDGE => Self::Acknowledge { seq: body.u64()? },
            WRITE_INPUT => {
                let id_len = body.u32()? as usize;
                let id = body.take(id_len)?;
                let id = std::str::from_utf8(id)
                    .map_err(|_| body.malformed("command id is not UTF-8"))?;
                Self::WriteInput {
                    command_id: CommandId::new(id),
                    bytes: body.rest().to_vec(),
                }
            }
            SIGNAL => {
                let signal = body.u8()?;
                let signal = Signal::from_byte(signal)
                    .ok_or_else(|| body.malformed(format!("signal {signal} is unknown")))?;
                Self::Signal { signal }
            }
            LINK_FRAME => Self::LinkFrame {
                bytes: body.rest().to_vec(),
            },
            LINK_REPLY => Self::LinkReply {
                link: body.u64()?,
                bytes: body.rest().to_vec(),
            },
            tag => return Err(ProtocolError::UnknownMessage { tag }),
        };
        body.finish()?;
        Ok(message)
    }
}

impl sealed::Wire for HolderMessage {
    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Welcome { protocol_version } => {
                out.push(WELCOME);
                out.extend_from_slice(&protocol_version.to_be_bytes());
            }
            Self::Rejected {
                protocol_version,
                reason,
            } => {
                out.push(REJECTED);
                out.extend_from_slice(&protocol_version.to_be_bytes());
                out.extend_from_slice(reason.as_bytes());
            }
            Self::Record(SpooledRecord { seq, record }) => {
                out.push(RECORD);
                out.extend_from_slice(&seq.to_be_bytes());
                out.push(record.kind());
                record.encode_payload(out);
            }
            Self::CursorOutOfRange {
                cursor,
                acknowledged,
                last,
            } => {
                out.push(CURSOR_OUT_OF_RANGE);
                out.extend_from_slice(&cursor.to_be_bytes());
                out.extend_from_slice(&acknowledged.to_be_bytes());
                out.extend_from_slice(&last.to_be_bytes());
            }
            Self::LinkQueued => out.push(LINK_QUEUED),
            Self::LinkReply { bytes } => {
                out.push(RELAYED_REPLY);
                out.extend_from_slice(bytes);
            }
        }
    }

    fn decode(tag: u8, body: &[u8]) -> Result<Self, ProtocolError> {
        let mut body = Body { tag, rest: body };
        let message = match tag {
            // A handshake message ignores what a later version appends to it.
            WELCOME => {
                return Ok(Self::Welcome {
                    protocol_version: body.u32()?,
                });
            }
            REJECTED => {
                let protocol_version = body.u32()?;
                let reason = std::str::from_utf8(body.rest())
                    .map_err(|_| body.malformed("reason is not UTF-8"))?;
                Self::Rejected {
                    protocol_version,
                    reason: reason.to_owned(),
                }
            }
            RECORD => {
                let seq = body.u64()?;
                let kind = body.u8()?;
                let record = Record::decode(kind, body.rest()).map_err(|d| body.malformed(d))?;
                Self::Record(SpooledRecord { seq, record })
            }
            CURSOR_OUT_OF_RANGE => Self::CursorOutOfRange {
                cursor: body.u64()?,
                acknowledged: body.u64()?,
                last: body.u64()?,
            },
            LINK_QUEUED => Self::LinkQueued,
            RELAYED_REPLY => Self::LinkReply {
                bytes: body.rest().to_vec(),
            },
            tag => return Err(ProtocolError::UnknownMessage { tag }),
        };
        body.finish()?;
        Ok(message)
    }
}

/// Reads a message's body field by field.
struct Body<'a> {
    tag: u8,
    rest: &'a [u8],
}

impl<'a> Body<'a> {
    fn malformed(&self, detail: impl Into<String>) -> ProtocolError {
        ProtocolError::Malformed {
            tag: self.tag,
            detail: detail.into(),
        }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], ProtocolError> {
        if len > self.rest.len() {
            return Err(self.malformed(format!("body ends {} bytes short", len - self.rest.len())));
        }
        let (taken, rest) = self.rest.split_at(len);
        self.rest = rest;
        Ok(taken)
    }

    fn u8(&mut self) -> Result<u8, ProtocolError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, ProtocolError> {
        Ok(u32::from_be_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }

    fn u64(&mut self) -> Result<u64, ProtocolError> {
        Ok(u64::from_be_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }

    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.rest)
    }

    fn finish(&self) -> Result<(), ProtocolError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(self.malformed(format!("{} trailing bytes", self.rest.len())))
        }
    }
}

/// Encodes one message, length prefix included.
///
/// Fails with [`ProtocolError::FrameTooLarge`] rather than produce a frame the peer must
/// refuse.
pub fn encode<M: Message>(message: &M) -> Result<Vec<u8>, ProtocolError> {
    let mut out = vec![0; LEN_PREFIX_LEN];
    message.encode_into(&mut out);
    let len = out.len() - LEN_PREFIX_LEN;
    if len > MAX_FRAME_LEN {
        return Err(ProtocolError::FrameTooLarge { len });
    }
    let len = u32::try_from(len).expect("MAX_FRAME_LEN fits in a u32");
    out[..LEN_PREFIX_LEN].copy_from_slice(&len.to_be_bytes());
    Ok(out)
}

/// Splits a byte stream into messages of type `M`, however its reads split or coalesce
/// them.
///
/// [`push`](Decoder::push) each read's bytes, then call
/// [`next_message`](Decoder::next_message) until it returns `Ok(None)`. A frame's length is
/// checked as soon as its prefix arrives, so an oversized frame is refused before its body
/// is buffered. After an error the stream can't be resynchronised: `next_message` keeps
/// returning that error, and the connection should close.
#[derive(Debug)]
pub struct Decoder<M> {
    buf: Vec<u8>,
    /// How many bytes at the front of `buf` belong to messages already returned.
    consumed: usize,
    failed: Option<ProtocolError>,
    message: PhantomData<fn() -> M>,
}

impl<M: Message> Default for Decoder<M> {
    fn default() -> Self {
        Self {
            buf: Vec::new(),
            consumed: 0,
            failed: None,
            message: PhantomData,
        }
    }
}

impl<M: Message> Decoder<M> {
    /// A decoder with nothing buffered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Buffers bytes read from the stream.
    pub fn push(&mut self, bytes: &[u8]) {
        if self.consumed > 0 {
            self.buf.drain(..self.consumed);
            self.consumed = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Returns the next complete message, or `Ok(None)` when more bytes are needed.
    pub fn next_message(&mut self) -> Result<Option<M>, ProtocolError> {
        if let Some(err) = &self.failed {
            return Err(err.clone());
        }
        match self.decode() {
            Err(err) => {
                self.failed = Some(err.clone());
                Err(err)
            }
            ok => ok,
        }
    }

    fn decode(&mut self) -> Result<Option<M>, ProtocolError> {
        let pending = &self.buf[self.consumed..];
        let Some((prefix, rest)) = pending.split_first_chunk::<LEN_PREFIX_LEN>() else {
            return Ok(None);
        };
        // A u32 always fits in usize on the 32- and 64-bit targets Stead builds for.
        let len = u32::from_be_bytes(*prefix) as usize;
        if len > MAX_FRAME_LEN {
            return Err(ProtocolError::FrameTooLarge { len });
        }
        if len == 0 {
            return Err(ProtocolError::EmptyFrame);
        }
        let Some(frame) = rest.get(..len) else {
            return Ok(None);
        };
        let message = M::decode(frame[0], &frame[1..])?;
        self.consumed += LEN_PREFIX_LEN + len;
        Ok(Some(message))
    }
}
