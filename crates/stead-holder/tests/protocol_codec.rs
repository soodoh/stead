//! Holder protocol v0 through its public codec: messages to bytes and back, however the
//! socket's reads split or coalesce them.

use stead_holder::protocol::{
    ClientMessage, Decoder, HolderMessage, MAX_FRAME_LEN, PROTOCOL_VERSION, ProtocolError, Role,
    Signal, encode,
};
use stead_holder::spool::{CommandId, ExitStatus, OutputStream, Record, SpooledRecord};

fn client_messages() -> Vec<ClientMessage> {
    vec![
        ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: Role::Steady,
        },
        ClientMessage::Hello {
            protocol_version: 7,
            role: Role::LinkShim,
        },
        ClientMessage::ReadFrom { cursor: 0 },
        ClientMessage::ReadFrom { cursor: u64::MAX },
        ClientMessage::Acknowledge { seq: 42 },
        ClientMessage::WriteInput {
            command_id: CommandId::new("01J0COMMAND"),
            bytes: b"{\"type\":\"user\"}\n".to_vec(),
        },
        ClientMessage::WriteInput {
            command_id: CommandId::new(""),
            bytes: Vec::new(),
        },
        ClientMessage::Signal {
            signal: Signal::Interrupt,
        },
        ClientMessage::Signal {
            signal: Signal::Terminate,
        },
        ClientMessage::Signal {
            signal: Signal::Kill,
        },
        ClientMessage::Signal {
            signal: Signal::Hangup,
        },
        ClientMessage::LinkFrame {
            bytes: b"{\"hook_event_name\":\"Stop\"}\x00\xff".to_vec(),
        },
        ClientMessage::LinkReply {
            link: 3,
            bytes: Vec::new(),
        },
    ]
}

fn holder_messages() -> Vec<HolderMessage> {
    let record = |seq, record| HolderMessage::Record(SpooledRecord { seq, record });
    vec![
        HolderMessage::Welcome {
            protocol_version: PROTOCOL_VERSION,
        },
        HolderMessage::Rejected {
            protocol_version: PROTOCOL_VERSION,
            reason: "protocol 7 is unsupported".to_owned(),
        },
        record(
            1,
            Record::Output {
                stream: OutputStream::Stdout,
                bytes: b"out".to_vec(),
            },
        ),
        record(
            2,
            Record::Output {
                stream: OutputStream::Stderr,
                bytes: b"err".to_vec(),
            },
        ),
        record(
            3,
            Record::InputWritten {
                command_id: CommandId::new("01J0COMMAND"),
            },
        ),
        record(
            4,
            Record::Exit {
                status: ExitStatus::Code(-1),
            },
        ),
        record(
            5,
            Record::Unknown {
                kind: 200,
                payload: b"later".to_vec(),
            },
        ),
        record(
            6,
            Record::LinkFrame {
                link: 3,
                bytes: b"frame".to_vec(),
            },
        ),
        HolderMessage::CursorOutOfRange {
            cursor: 1,
            acknowledged: 3,
            last: 9,
        },
        HolderMessage::LinkQueued,
        HolderMessage::LinkReply {
            bytes: b"reply".to_vec(),
        },
    ]
}

fn decode_all<M>(decoder: &mut Decoder<M>) -> Vec<M>
where
    M: stead_holder::protocol::Message,
{
    let mut out = Vec::new();
    while let Some(message) = decoder.next_message().unwrap() {
        out.push(message);
    }
    out
}

#[test]
fn hello_has_a_fixed_layout() {
    let bytes = encode(&ClientMessage::Hello {
        protocol_version: 0,
        role: Role::Steady,
    })
    .unwrap();
    // Length 6, tag 0, protocol version 0, role 0.
    assert_eq!(bytes, [0, 0, 0, 6, 0, 0, 0, 0, 0, 0]);
}

#[test]
fn write_input_has_a_fixed_layout() {
    let bytes = encode(&ClientMessage::WriteInput {
        command_id: CommandId::new("c1"),
        bytes: b"hi\n".to_vec(),
    })
    .unwrap();
    // Length 10, tag 3, command id length 2, "c1", then the input bytes.
    assert_eq!(
        bytes,
        [0, 0, 0, 10, 3, 0, 0, 0, 2, b'c', b'1', b'h', b'i', b'\n']
    );
}

#[test]
fn a_record_has_a_fixed_layout() {
    let bytes = encode(&HolderMessage::Record(SpooledRecord {
        seq: 7,
        record: Record::Output {
            stream: OutputStream::Stderr,
            bytes: b"e".to_vec(),
        },
    }))
    .unwrap();
    // Length 11, tag 2, seq 7, the spool's kind 2 (stderr), then the payload.
    assert_eq!(bytes, [0, 0, 0, 11, 2, 0, 0, 0, 0, 0, 0, 0, 7, 2, b'e']);
}

#[test]
fn every_message_round_trips_coalesced_in_one_read() {
    let mut stream = Vec::new();
    for message in client_messages() {
        stream.extend(encode(&message).unwrap());
    }
    let mut decoder = Decoder::<ClientMessage>::new();
    decoder.push(&stream);
    assert_eq!(decode_all(&mut decoder), client_messages());

    let mut stream = Vec::new();
    for message in holder_messages() {
        stream.extend(encode(&message).unwrap());
    }
    let mut decoder = Decoder::<HolderMessage>::new();
    decoder.push(&stream);
    assert_eq!(decode_all(&mut decoder), holder_messages());
}

#[test]
fn every_message_round_trips_split_at_every_byte() {
    let mut stream = Vec::new();
    for message in holder_messages() {
        stream.extend(encode(&message).unwrap());
    }
    let mut decoder = Decoder::<HolderMessage>::new();
    let mut decoded = Vec::new();
    for byte in &stream {
        decoder.push(std::slice::from_ref(byte));
        decoded.extend(decode_all(&mut decoder));
    }
    assert_eq!(decoded, holder_messages());

    let mut stream = Vec::new();
    for message in client_messages() {
        stream.extend(encode(&message).unwrap());
    }
    let mut decoder = Decoder::<ClientMessage>::new();
    let mut decoded = Vec::new();
    for chunk in stream.chunks(3) {
        decoder.push(chunk);
        decoded.extend(decode_all(&mut decoder));
    }
    assert_eq!(decoded, client_messages());
}

#[test]
fn an_oversized_frame_is_refused_from_its_prefix() {
    let mut decoder = Decoder::<ClientMessage>::new();
    let len = u32::try_from(MAX_FRAME_LEN + 1).unwrap();
    decoder.push(&len.to_be_bytes());
    assert_eq!(
        decoder.next_message(),
        Err(ProtocolError::FrameTooLarge {
            len: MAX_FRAME_LEN + 1
        })
    );
}

#[test]
fn encoding_an_oversized_message_is_refused() {
    let message = ClientMessage::WriteInput {
        command_id: CommandId::new("c"),
        bytes: vec![0; MAX_FRAME_LEN],
    };
    assert!(matches!(
        encode(&message),
        Err(ProtocolError::FrameTooLarge { .. })
    ));
}

#[test]
fn an_empty_frame_is_refused() {
    let mut decoder = Decoder::<HolderMessage>::new();
    decoder.push(&[0, 0, 0, 0]);
    assert_eq!(decoder.next_message(), Err(ProtocolError::EmptyFrame));
}

#[test]
fn an_unknown_tag_is_refused() {
    let mut decoder = Decoder::<ClientMessage>::new();
    decoder.push(&[0, 0, 0, 1, 99]);
    assert_eq!(
        decoder.next_message(),
        Err(ProtocolError::UnknownMessage { tag: 99 })
    );
}

#[test]
fn malformed_bodies_are_refused() {
    let cases: &[&[u8]] = &[
        // A hello cut short of its role.
        &[0, 0, 0, 5, 0, 0, 0, 0, 0],
        // A read with a trailing byte.
        &[0, 0, 0, 10, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        // Input whose command id runs past the frame.
        &[0, 0, 0, 6, 3, 0, 0, 0, 9, b'c'],
        // Input whose command id isn't UTF-8.
        &[0, 0, 0, 6, 3, 0, 0, 0, 1, 0xff],
        // A signal that doesn't exist.
        &[0, 0, 0, 2, 4, 0],
    ];
    for bytes in cases {
        let mut decoder = Decoder::<ClientMessage>::new();
        decoder.push(bytes);
        assert!(
            matches!(decoder.next_message(), Err(ProtocolError::Malformed { .. })),
            "{bytes:?}"
        );
    }

    let mut decoder = Decoder::<HolderMessage>::new();
    // An exit record with a status tag that doesn't exist.
    decoder.push(&[0, 0, 0, 15, 2, 0, 0, 0, 0, 0, 0, 0, 1, 4, 7, 0, 0, 0, 0]);
    assert!(matches!(
        decoder.next_message(),
        Err(ProtocolError::Malformed { tag: 2, .. })
    ));
}

#[test]
fn an_error_ends_the_stream() {
    let mut decoder = Decoder::<ClientMessage>::new();
    decoder.push(&[0, 0, 0, 1, 99]);
    decoder.push(&encode(&ClientMessage::ReadFrom { cursor: 1 }).unwrap());
    let first = decoder.next_message();
    assert!(first.is_err());
    assert_eq!(decoder.next_message(), first);
}

#[test]
fn welcome_and_rejected_have_a_fixed_layout() {
    let welcome = encode(&HolderMessage::Welcome {
        protocol_version: 0,
    })
    .unwrap();
    // Length 5, tag 0, protocol version 0.
    assert_eq!(welcome, [0, 0, 0, 5, 0, 0, 0, 0, 0]);
    let rejected = encode(&HolderMessage::Rejected {
        protocol_version: 0,
        reason: "no".to_owned(),
    })
    .unwrap();
    // Length 7, tag 1, protocol version 0, then the reason.
    assert_eq!(rejected, [0, 0, 0, 7, 1, 0, 0, 0, 0, b'n', b'o']);
}

#[test]
fn a_later_handshake_still_yields_its_version() {
    // A hello from a later version, with a role this build doesn't know and an extra field.
    let mut decoder = Decoder::<ClientMessage>::new();
    decoder.push(&[0, 0, 0, 9, 0, 0, 0, 0, 3, 7, 0xaa, 0xbb, 0xcc]);
    assert_eq!(
        decoder.next_message(),
        Ok(Some(ClientMessage::Hello {
            protocol_version: 3,
            role: Role::Unknown(7),
        }))
    );
    let mut decoder = Decoder::<HolderMessage>::new();
    decoder.push(&[0, 0, 0, 7, 0, 0, 0, 0, 3, 0xaa, 0xbb]);
    assert_eq!(
        decoder.next_message(),
        Ok(Some(HolderMessage::Welcome {
            protocol_version: 3
        }))
    );
}
