//! Holder protocol v1 through its public codec: messages to bytes and back, however the
//! socket's reads split or coalesce them.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use stead_holder::protocol::{
    ClientMessage, ColourScheme, Decoder, HolderMessage, MAX_FRAME_LEN, PROTOCOL_VERSION, Palette,
    ProtocolError, PtySize, Rgb, Role, Signal, TerminalReport, encode,
};
use stead_holder::spool::{CommandId, ExitStatus, OutputStream, Record, SpooledRecord};

fn size(columns: u16, rows: u16) -> PtySize {
    PtySize::new(columns, rows).unwrap()
}

fn light_palette() -> Palette {
    let mut palette = Palette {
        foreground: Rgb { r: 1, g: 2, b: 3 },
        background: Rgb { r: 4, g: 5, b: 6 },
        cursor: Some(Rgb { r: 7, g: 8, b: 9 }),
        scheme: ColourScheme::Light,
        ..Palette::default()
    };
    palette.colours[255] = Rgb {
        r: 10,
        g: 11,
        b: 12,
    };
    palette
}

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
        ClientMessage::LinkBroadcast {
            bytes: b"{\"type\":\"tools_cache\"}\x00\xff".to_vec(),
        },
        ClientMessage::LinkBroadcast { bytes: Vec::new() },
        ClientMessage::Attach { request: 1 },
        ClientMessage::Resize {
            size: size(300, 24),
            request: u64::MAX,
        },
        ClientMessage::SetPalette {
            palette: Box::default(),
        },
        ClientMessage::SetPalette {
            palette: Box::new(light_palette()),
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
        HolderMessage::Snapshot {
            size: size(80, 24),
            resync: true,
            more: true,
            answers: 7,
            bytes: b"\x1b[Hscre".to_vec(),
        },
        HolderMessage::Snapshot {
            size: size(80, 24),
            resync: false,
            more: false,
            answers: 7,
            bytes: b"en".to_vec(),
        },
        HolderMessage::TerminalOutput {
            bytes: b"\x1b[31m\xff".to_vec(),
        },
        HolderMessage::TerminalReport(TerminalReport::Title(String::new())),
        HolderMessage::TerminalReport(TerminalReport::Title("vim — notes".to_owned())),
        HolderMessage::TerminalReport(TerminalReport::WorkingDirectory(
            OsStr::from_bytes(b"/srv/\xff").into(),
        )),
        HolderMessage::TerminalReport(TerminalReport::Bell { count: 300 }),
        HolderMessage::TerminalReport(TerminalReport::ForegroundProgram {
            name: "fish".to_owned(),
            is_shell: true,
        }),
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
fn link_broadcast_has_a_fixed_layout() {
    let bytes = encode(&ClientMessage::LinkBroadcast {
        bytes: b"ok".to_vec(),
    })
    .unwrap();
    // Length 3, tag 10, then the frame bytes.
    assert_eq!(bytes, [0, 0, 0, 3, 10, b'o', b'k']);
}

#[test]
fn pty_messages_have_a_fixed_layout() {
    let resize = encode(&ClientMessage::Resize {
        size: size(300, 24),
        request: 2,
    });
    // Length 13, tag 8, 300 columns, 24 rows, request 2.
    assert_eq!(
        resize.unwrap(),
        [0, 0, 0, 13, 8, 1, 44, 0, 24, 0, 0, 0, 0, 0, 0, 0, 2]
    );

    let attach = encode(&ClientMessage::Attach { request: 1 });
    // Length 9, tag 7, request 1.
    assert_eq!(attach.unwrap(), [0, 0, 0, 9, 7, 0, 0, 0, 0, 0, 0, 0, 1]);

    let palette = encode(&ClientMessage::SetPalette {
        palette: Box::new(light_palette()),
    })
    .unwrap();
    // Length 780, tag 9, light, the foreground, the background, a cursor colour and it.
    let start = [0, 0, 3, 12, 9, 1, 1, 2, 3, 4, 5, 6, 1, 7, 8, 9];
    assert_eq!(palette[..start.len()], start);
    // Then the table.
    assert_eq!(palette.len(), start.len() + 256 * 3);
    assert!(palette.ends_with(&[10, 11, 12]));

    let snapshot = encode(&HolderMessage::Snapshot {
        size: size(80, 24),
        resync: true,
        more: false,
        answers: 2,
        bytes: b"hi".to_vec(),
    });
    // Length 17, tag 6, 80 columns, 24 rows, resync, no more parts, request 2, then the bytes.
    assert_eq!(
        snapshot.unwrap(),
        [
            0, 0, 0, 17, 6, 0, 80, 0, 24, 1, 0, 0, 0, 0, 0, 0, 0, 0, 2, b'h', b'i'
        ]
    );

    let report = encode(&HolderMessage::TerminalReport(
        TerminalReport::ForegroundProgram {
            name: "sh".to_owned(),
            is_shell: true,
        },
    ));
    // Length 5, tag 8, kind 4, the shell, then its name.
    assert_eq!(report.unwrap(), [0, 0, 0, 5, 8, 4, 1, b's', b'h']);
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
        // A resize to 0 rows.
        &[0, 0, 0, 5, 8, 0, 80, 0, 0],
        // A palette of a scheme that doesn't exist.
        &[0, 0, 0, 2, 9, 2],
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
