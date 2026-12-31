//! How frames travel on a connection: length-prefixed on the Unix socket, and one to a WebSocket
//! message on `/ws`.
//!
//! None of this touches the socket. What a WebSocket itself wants to answer, to a ping or a close,
//! comes out as bytes that the session sends in turn.

use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};

use stead_protocol::codec::{Frame, MAX_FRAME_LEN, ProtocolError, length_prefixed, websocket};
use tungstenite::error::CapacityError;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tungstenite::{Message, WebSocket};

/// Turns the frames for a client into bytes.
pub(super) enum Encoder {
    LengthPrefixed,
    WebSocket(Box<WebSocket<Buffers>>),
}

impl Encoder {
    pub(super) fn web_socket() -> Self {
        Self::WebSocket(Box::new(web_socket()))
    }

    /// The bytes of `frame`. It fails when the frame is too large to send.
    pub(super) fn encode(&mut self, frame: &Frame) -> Result<Vec<u8>, ProtocolError> {
        let socket = match self {
            Self::LengthPrefixed => return length_prefixed::encode(frame),
            Self::WebSocket(socket) => socket,
        };
        let message = match websocket::encode(frame)? {
            websocket::Message::Text(json) => Message::text(json),
            websocket::Message::Binary(bytes) => Message::binary(bytes),
        };
        socket
            .write(message)
            .expect("a buffer in memory takes every message");
        Ok(socket.get_mut().take_outgoing())
    }

    /// The bytes that say goodbye. No frame may follow them.
    pub(super) fn close(&mut self) -> Vec<u8> {
        let Self::WebSocket(socket) = self else {
            return Vec::new();
        };
        // It can't fail to go into a buffer.
        let _ = socket.close(Some(goodbye(CloseCode::Normal)));
        socket.get_mut().take_outgoing()
    }
}

/// What a client sent.
pub(super) enum Received {
    /// A frame.
    Frame(Frame),
    /// Something that is answered with these bytes, and no concern of the session's.
    Reply(Vec<u8>),
}

/// Why nothing more comes from a client.
pub(super) enum End {
    /// It broke the protocol.
    Broken(ProtocolError),
    /// It closed the WebSocket, or broke the rules of that. These bytes, if any, are the last that
    /// it may be sent.
    Closed(Vec<u8>),
}

/// Gets the frames out of a client's bytes.
pub(super) enum Decoder {
    LengthPrefixed(length_prefixed::Decoder),
    WebSocket(Box<WebSocket<Buffers>>),
}

impl Decoder {
    pub(super) fn length_prefixed() -> Self {
        Self::LengthPrefixed(length_prefixed::Decoder::new())
    }

    pub(super) fn web_socket() -> Self {
        Self::WebSocket(Box::new(web_socket()))
    }

    pub(super) fn push(&mut self, bytes: &[u8]) {
        match self {
            Self::LengthPrefixed(decoder) => decoder.push(bytes),
            Self::WebSocket(socket) => socket.get_mut().incoming.extend(bytes),
        }
    }

    /// What comes next in the bytes so far, or `None` until there are more.
    pub(super) fn next(&mut self) -> Result<Option<Received>, End> {
        match self {
            Self::LengthPrefixed(decoder) => {
                let frame = decoder.next_frame().map_err(End::Broken)?;
                Ok(frame.map(Received::Frame))
            }
            Self::WebSocket(socket) => next_message(socket),
        }
    }
}

fn next_message(socket: &mut WebSocket<Buffers>) -> Result<Option<Received>, End> {
    loop {
        let message = socket.read();
        // Reading on is what answers an earlier ping.
        let message = match message {
            Ok(Message::Text(json)) => websocket::Message::Text(json.to_string()),
            Ok(Message::Binary(bytes)) => websocket::Message::Binary(bytes.into()),
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
            Ok(Message::Close(_)) => {
                // Puts the answer to it in the buffer, and then says that the connection is over.
                let _ = socket.flush();
                return Err(End::Closed(socket.get_mut().take_outgoing()));
            }
            Err(tungstenite::Error::Io(error)) if error.kind() == ErrorKind::WouldBlock => {
                let reply = socket.get_mut().take_outgoing();
                return Ok((!reply.is_empty()).then_some(Received::Reply(reply)));
            }
            Err(tungstenite::Error::Capacity(CapacityError::MessageTooLong { size, .. })) => {
                return Err(End::Broken(ProtocolError::FrameTooLarge { len: size }));
            }
            Err(tungstenite::Error::Utf8(detail)) => {
                return Err(End::Broken(ProtocolError::InvalidControlFrame { detail }));
            }
            Err(error) => {
                tracing::debug!(%error, "a client broke the rules of WebSocket");
                let _ = socket.close(Some(goodbye(CloseCode::Protocol)));
                return Err(End::Closed(socket.get_mut().take_outgoing()));
            }
        };
        let frame = websocket::decode(message).map_err(End::Broken)?;
        return Ok(Some(Received::Frame(frame)));
    }
}

fn goodbye(code: CloseCode) -> CloseFrame {
    CloseFrame {
        code,
        reason: "".into(),
    }
}

/// The server's side of the WebSocket protocol, after the opening handshake.
fn web_socket() -> WebSocket<Buffers> {
    let config = WebSocketConfig::default()
        .write_buffer_size(0)
        .max_message_size(Some(MAX_FRAME_LEN))
        .max_frame_size(Some(MAX_FRAME_LEN));
    WebSocket::from_raw_socket(Buffers::default(), Role::Server, Some(config))
}

/// Bytes on their way to and from the WebSocket protocol, which never sees the socket itself.
#[derive(Default)]
pub(super) struct Buffers {
    incoming: VecDeque<u8>,
    outgoing: Vec<u8>,
}

impl Buffers {
    fn take_outgoing(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outgoing)
    }
}

impl Read for Buffers {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.incoming.is_empty() {
            return Err(ErrorKind::WouldBlock.into());
        }
        self.incoming.read(buf)
    }
}

impl Write for Buffers {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.outgoing.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use stead_protocol::ControlFrame;

    use super::*;

    /// A client's end, whose messages go through memory.
    fn client() -> WebSocket<Buffers> {
        WebSocket::from_raw_socket(Buffers::default(), Role::Client, None)
    }

    #[test]
    fn a_client_of_the_web_socket_gets_each_frame_as_one_message() {
        let mut encoder = Encoder::web_socket();
        let mut client = client();
        let stream = Frame::Stream {
            stream_id: 7,
            bytes: b"ls\r\n".to_vec(),
        };
        for frame in [
            Frame::Control(ControlFrame::Welcome { device_id: None }),
            stream,
        ] {
            let bytes = encoder.encode(&frame).unwrap();
            client.get_mut().incoming.extend(bytes);
        }
        client.get_mut().incoming.extend(encoder.close());
        assert_eq!(
            client.read().unwrap(),
            Message::text(r#"{"type":"welcome"}"#)
        );
        assert_eq!(
            client.read().unwrap(),
            Message::binary(&b"\0\0\0\x07ls\r\n"[..])
        );
        assert!(matches!(client.read(), Ok(Message::Close(Some(_)))));
    }

    #[test]
    fn frames_come_out_whole_and_in_order_however_the_bytes_arrive() {
        let mut client = client();
        client.write(Message::binary(&b"\0\0\0\x07a"[..])).unwrap();
        client.write(Message::Ping("now".into())).unwrap();
        client.write(Message::binary(&b"\0\0\0\x07b"[..])).unwrap();
        client.flush().unwrap();

        let mut decoder = Decoder::web_socket();
        let (mut bytes, mut replies) = (Vec::new(), Vec::new());
        for byte in client.get_mut().take_outgoing() {
            decoder.push(&[byte]);
            while let Some(received) = decoder.next().ok().unwrap() {
                match received {
                    Received::Frame(Frame::Stream { bytes: more, .. }) => bytes.extend(more),
                    Received::Frame(frame) => panic!("not a stream frame: {frame:?}"),
                    Received::Reply(more) => replies.extend(more),
                }
            }
        }
        assert_eq!(bytes, b"ab");
        client.get_mut().incoming.extend(replies);
        assert_eq!(client.read().unwrap(), Message::Pong("now".into()));
    }

    #[test]
    fn a_message_that_is_too_large_breaks_the_protocol() {
        let mut client = client();
        client
            .send(Message::binary(vec![0; MAX_FRAME_LEN + 1]))
            .unwrap();
        let mut decoder = Decoder::web_socket();
        decoder.push(&client.get_mut().take_outgoing());
        assert!(matches!(
            decoder.next(),
            Err(End::Broken(ProtocolError::FrameTooLarge { .. }))
        ));
    }
}
