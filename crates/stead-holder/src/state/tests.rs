//! The holder's rules through [`HolderState`], with a real spool, no threads and no sleeps.

use std::path::PathBuf;

use super::*;
use crate::protocol::{PROTOCOL_VERSION, Role};
use crate::spool::SpooledRecord;
use crate::support::TempDir;

/// A holder whose connections are plain names.
struct Holder {
    state: HolderState<&'static str>,
    dir: TempDir,
}

impl Holder {
    fn new() -> Self {
        let dir = TempDir::new("state");
        let spool = Spool::create(dir.path().join("h.spool")).unwrap();
        Self {
            state: HolderState::new(spool),
            dir,
        }
    }

    fn spool_path(&self) -> PathBuf {
        self.dir.path().join("h.spool")
    }

    /// Connects Steady, whatever connection that replaces.
    fn steady(&mut self) -> SteadyConn {
        self.state.steady_connected("steady").unwrap().0
    }
}

fn write_input(id: &str) -> ClientMessage {
    ClientMessage::WriteInput {
        command_id: CommandId::new(id),
        bytes: format!("input {id}").into_bytes(),
    }
}

fn input(id: &str) -> Step<Input> {
    Step::Ready(Input {
        command_id: CommandId::new(id),
        bytes: format!("input {id}").into_bytes(),
    })
}

const KILL: ClientMessage = ClientMessage::Signal {
    signal: Signal::Kill,
};

#[test]
fn a_new_steady_connection_replaces_the_one_before() {
    let mut holder = Holder::new();
    let state = &mut holder.state;
    let (_, replaced) = state.steady_connected("first").unwrap();
    assert_eq!(replaced, None);
    let (_, replaced) = state.steady_connected("second").unwrap();
    assert_eq!(replaced, Some("first"));
}

#[test]
fn input_keeps_its_order_when_the_old_connection_sends_before_it_is_replaced() {
    let mut holder = Holder::new();
    let old = holder.steady();
    let state = &mut holder.state;
    assert_eq!(
        state.steady_message(old, write_input("1")),
        Received::Continue
    );
    let (new, _) = state.steady_connected("new").unwrap();
    assert_eq!(
        state.steady_message(new, write_input("1")),
        Received::Continue
    );
    assert_eq!(
        state.steady_message(new, write_input("2")),
        Received::Continue
    );

    assert_eq!(state.next_input(), input("1"));
    assert_eq!(state.next_input(), input("2"));
    assert_eq!(state.next_input(), Step::Wait);
}

#[test]
fn input_keeps_its_order_when_the_old_connection_sends_after_it_is_replaced() {
    let mut holder = Holder::new();
    let old = holder.steady();
    let new = holder.steady();
    let state = &mut holder.state;
    assert_eq!(state.steady_message(old, write_input("1")), Received::Stop);
    assert_eq!(
        state.steady_message(new, write_input("1")),
        Received::Continue
    );
    assert_eq!(
        state.steady_message(new, write_input("2")),
        Received::Continue
    );

    assert_eq!(state.next_input(), input("1"));
    assert_eq!(state.next_input(), input("2"));
    assert_eq!(state.next_input(), Step::Wait);
}

#[test]
fn a_resend_of_input_already_taken_is_skipped() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    state.steady_message(conn, write_input("1"));
    assert_eq!(state.next_input(), input("1"));
    assert_eq!(
        state.steady_message(conn, write_input("1")),
        Received::Continue
    );
    assert_eq!(state.next_input(), Step::Wait);
}

#[test]
fn only_the_current_connection_can_signal_the_child() {
    let mut holder = Holder::new();
    let old = holder.steady();
    let new = holder.steady();
    let state = &mut holder.state;
    assert_eq!(state.steady_message(old, KILL), Received::Stop);
    assert_eq!(
        state.steady_message(new, KILL),
        Received::Signal(Signal::Kill)
    );
}

#[test]
fn what_steady_sent_before_it_closed_still_applies() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    state.steady_closed(conn);
    assert_eq!(
        state.steady_message(conn, write_input("1")),
        Received::Continue
    );
    assert_eq!(state.next_input(), input("1"));
    assert_eq!(
        state.steady_message(conn, KILL),
        Received::Signal(Signal::Kill)
    );
}

#[test]
fn a_child_that_ended_gets_no_signal_or_new_input_but_queued_input_drains() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    state.steady_message(conn, write_input("1"));
    state.steady_message(conn, write_input("2"));
    state.child_ended();

    assert_eq!(state.steady_message(conn, KILL), Received::Continue);
    assert_eq!(
        state.steady_message(conn, write_input("3")),
        Received::Continue
    );
    assert_eq!(state.next_input(), input("1"));
    assert_eq!(state.next_input(), input("2"));
    assert_eq!(state.next_input(), Step::Stop);
}

#[test]
fn closed_input_drops_what_is_queued_and_what_comes_later() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    state.steady_message(conn, write_input("1"));
    state.input_closed();
    assert_eq!(state.next_input(), Step::Stop);
    assert_eq!(
        state.steady_message(conn, write_input("2")),
        Received::Continue
    );
    assert_eq!(state.next_input(), Step::Stop);
    // The child itself may still be running.
    assert_eq!(
        state.steady_message(conn, KILL),
        Received::Signal(Signal::Kill)
    );
}

#[test]
fn a_command_id_too_long_to_spool_closes_the_connection() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    let longest = "a".repeat(8 * 1024 * 1024);
    let too_long = format!("{longest}a");
    assert_eq!(
        state.steady_message(conn, write_input(&too_long)),
        Received::Close
    );
    assert_eq!(state.next_input(), Step::Wait);
    assert_eq!(state.next_for_steady(conn), Step::Stop);

    let (conn, _) = state.steady_connected("next").unwrap();
    assert_eq!(
        state.steady_message(conn, write_input(&longest)),
        Received::Continue
    );
    assert_eq!(state.next_input(), input(&longest));
}

#[test]
fn a_message_only_others_send_closes_steadys_connection() {
    for message in [
        ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: Role::Steady,
        },
        ClientMessage::LinkFrame {
            bytes: b"frame".to_vec(),
        },
    ] {
        let mut holder = Holder::new();
        let conn = holder.steady();
        assert_eq!(holder.state.steady_message(conn, message), Received::Close);
        assert_eq!(holder.state.next_for_steady(conn), Step::Stop);
    }
}

fn read_from(cursor: Seq) -> ClientMessage {
    ClientMessage::ReadFrom { cursor }
}

fn acknowledge(seq: Seq) -> ClientMessage {
    ClientMessage::Acknowledge { seq }
}

/// The seqs of the records in the next batch for Steady.
fn next_seqs<C>(state: &mut HolderState<C>, conn: SteadyConn) -> Vec<Seq> {
    match state.next_for_steady(conn) {
        Step::Ready(messages) => messages
            .into_iter()
            .map(|message| match message {
                HolderMessage::Record(record) => record.seq,
                other => panic!("expected a record, got {other:?}"),
            })
            .collect(),
        Step::Wait | Step::Stop | Step::Close => panic!("expected records"),
    }
}

/// Every record left in the spool, as a new Steady connection reads them. It replaces the
/// current connection.
fn spooled<C>(state: &mut HolderState<C>, handle: C) -> Vec<Record> {
    let (conn, _) = state.steady_connected(handle).unwrap();
    let _ = state.steady_message(conn, read_from(0));
    let mut records = Vec::new();
    while let Step::Ready(messages) = state.next_for_steady(conn) {
        for message in messages {
            match message {
                HolderMessage::Record(record) => records.push(record.record),
                other => panic!("expected a record, got {other:?}"),
            }
        }
    }
    records
}

fn stdout(bytes: &[u8]) -> Record {
    Record::Output {
        stream: OutputStream::Stdout,
        bytes: bytes.to_vec(),
    }
}

/// Spools `count` records of output.
fn output<C>(state: &mut HolderState<C>, count: usize) {
    for _ in 0..count {
        state.output(OutputStream::Stdout, b"x");
    }
}

#[test]
fn records_stream_in_order_and_in_batches_until_steady_has_caught_up() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    output(state, 70);
    // Nothing is sent before Steady asks.
    assert_eq!(state.next_for_steady(conn), Step::Wait);

    state.steady_message(conn, read_from(0));
    assert_eq!(next_seqs(state, conn), (1..=64).collect::<Vec<_>>());
    assert_eq!(next_seqs(state, conn), (65..=70).collect::<Vec<_>>());
    assert_eq!(state.next_for_steady(conn), Step::Wait);

    output(state, 1);
    assert_eq!(next_seqs(state, conn), [71]);
    assert_eq!(state.next_for_steady(conn), Step::Wait);
}

#[test]
fn a_later_read_from_overwrites_one_not_acted_on() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    output(state, 5);
    state.steady_message(conn, read_from(99));
    state.steady_message(conn, read_from(3));
    assert_eq!(next_seqs(state, conn), [4, 5]);
    // Steady may read again what it already has.
    state.steady_message(conn, read_from(4));
    assert_eq!(next_seqs(state, conn), [5]);
}

#[test]
fn a_cursor_outside_the_spool_is_reported_and_stops_streaming() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    output(state, 5);
    state.steady_message(conn, acknowledge(2));
    for cursor in [1, 6] {
        state.steady_message(conn, read_from(2));
        assert_eq!(next_seqs(state, conn), [3, 4, 5]);
        state.steady_message(conn, read_from(cursor));
        assert_eq!(
            state.next_for_steady(conn),
            Step::Ready(vec![HolderMessage::CursorOutOfRange {
                cursor,
                acknowledged: 2,
                last: 5,
            }])
        );
        assert_eq!(state.next_for_steady(conn), Step::Wait);
    }
    output(state, 1);
    assert_eq!(state.next_for_steady(conn), Step::Wait);
    // The ends of the range are in it.
    state.steady_message(conn, read_from(6));
    assert_eq!(state.next_for_steady(conn), Step::Wait);
    state.steady_message(conn, read_from(2));
    assert_eq!(next_seqs(state, conn), [3, 4, 5, 6]);
}

#[test]
fn an_acknowledgement_past_the_cursor_skips_what_it_removed() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    output(state, 70);
    state.steady_message(conn, read_from(0));
    assert_eq!(next_seqs(state, conn).len(), 64);
    assert_eq!(
        state.steady_message(conn, acknowledge(67)),
        Received::Continue
    );
    assert_eq!(next_seqs(state, conn), [68, 69, 70]);
}

#[test]
fn an_acknowledgement_the_spool_refuses_closes_the_connection() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    output(state, 1);
    state.steady_message(conn, read_from(0));
    assert_eq!(state.steady_message(conn, acknowledge(2)), Received::Close);
    assert_eq!(state.next_for_steady(conn), Step::Stop);
}

#[test]
fn a_spool_that_cannot_be_read_closes_the_connection() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    output(&mut holder.state, 1);
    // Truncate the file behind the spool's back.
    std::fs::OpenOptions::new()
        .write(true)
        .open(holder.spool_path())
        .unwrap()
        .set_len(0)
        .unwrap();
    holder.state.steady_message(conn, read_from(0));
    assert_eq!(holder.state.next_for_steady(conn), Step::Close);
    assert_eq!(holder.state.next_for_steady(conn), Step::Stop);
}

#[test]
fn a_replaced_connection_has_no_effect_on_the_newer_one() {
    let mut holder = Holder::new();
    let old = holder.steady();
    let new = holder.steady();
    let state = &mut holder.state;
    output(state, 3);
    assert_eq!(state.steady_message(old, acknowledge(3)), Received::Stop);
    assert_eq!(state.steady_message(old, read_from(0)), Received::Stop);
    assert_eq!(state.next_for_steady(old), Step::Stop);
    assert_eq!(state.next_for_steady(new), Step::Wait);

    state.steady_closed(old);
    state.steady_message(new, read_from(0));
    assert_eq!(next_seqs(state, new), [1, 2, 3]);
}

#[test]
fn a_closed_connection_is_sent_nothing_but_can_still_acknowledge() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    output(state, 3);
    state.steady_message(conn, read_from(0));
    state.steady_closed(conn);
    assert_eq!(state.next_for_steady(conn), Step::Stop);
    assert_eq!(
        state.steady_message(conn, acknowledge(2)),
        Received::Continue
    );

    let (next, _) = state.steady_connected("next").unwrap();
    state.steady_message(next, read_from(2));
    assert_eq!(next_seqs(state, next), [3]);
}

#[test]
fn written_input_is_recorded_for_steady() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    state.steady_message(conn, write_input("1"));
    assert_eq!(state.next_input(), input("1"));
    assert_eq!(spooled(state, "before"), []);
    state.input_written(CommandId::new("1"));
    assert_eq!(
        spooled(state, "after"),
        [Record::InputWritten {
            command_id: CommandId::new("1")
        }]
    );
}

#[test]
fn only_acknowledging_the_exit_ends_the_holder() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    state.output(OutputStream::Stdout, b"bye");
    state.child_ended();
    // The last record is not the exit yet.
    assert_eq!(
        state.steady_message(conn, acknowledge(1)),
        Received::Continue
    );
    state.output(OutputStream::Stderr, b"bye");
    state.exited(ExitStatus::Code(3));
    assert_eq!(
        state.steady_message(conn, acknowledge(2)),
        Received::Continue
    );
    state.steady_message(conn, read_from(2));
    assert_eq!(
        state.next_for_steady(conn),
        Step::Ready(vec![HolderMessage::Record(SpooledRecord {
            seq: 3,
            record: Record::Exit {
                status: ExitStatus::Code(3)
            }
        })])
    );

    assert_eq!(state.steady_message(conn, acknowledge(3)), Received::End);
    assert_eq!(state.next_for_steady(conn), Step::Stop);
    assert_eq!(state.steady_message(conn, KILL), Received::Stop);
    assert_eq!(state.steady_connected("late"), None);
}

#[test]
fn the_exit_can_be_acknowledged_by_a_connection_that_closed() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    state.exited(ExitStatus::Code(0));
    state.steady_closed(conn);
    assert_eq!(state.steady_message(conn, acknowledge(1)), Received::End);
}

#[test]
fn nothing_is_spooled_after_the_exit() {
    let mut holder = Holder::new();
    let state = &mut holder.state;
    state.output(OutputStream::Stdout, b"last");
    let exit = Record::Exit {
        status: ExitStatus::Signal(9),
    };
    state.exited(ExitStatus::Signal(9));
    state.output(OutputStream::Stdout, b"late");
    state.input_written(CommandId::new("late"));
    state.exited(ExitStatus::Code(0));
    assert_eq!(spooled(state, "steady"), [stdout(b"last"), exit]);
}

#[test]
fn ending_releases_the_spool_and_returns_steadys_handle() {
    let mut holder = Holder::new();
    // No exit was acknowledged, as when the holder can't accept connections any more.
    let conn = holder.steady();
    output(&mut holder.state, 1);
    assert_eq!(holder.state.end(), Some("steady"));
    let mut spool = Spool::open(holder.spool_path()).unwrap();
    assert_eq!(spool.read_from(0, 9).unwrap().len(), 1);

    let state = &mut holder.state;
    assert_eq!(state.steady_message(conn, KILL), Received::Stop);
    assert_eq!(state.next_for_steady(conn), Step::Stop);
    assert_eq!(state.steady_connected("late"), None);
    // The child's threads may still report.
    output(state, 1);
    state.input_written(CommandId::new("1"));
    state.exited(ExitStatus::Code(0));
    assert_eq!(state.end(), None);
}

fn frame(bytes: &[u8]) -> ClientMessage {
    ClientMessage::LinkFrame {
        bytes: bytes.to_vec(),
    }
}

fn reply(link: LinkId, bytes: &[u8]) -> ClientMessage {
    ClientMessage::LinkReply {
        link,
        bytes: bytes.to_vec(),
    }
}

fn relayed(bytes: &[u8]) -> Step<HolderMessage> {
    Step::Ready(HolderMessage::LinkReply {
        bytes: bytes.to_vec(),
    })
}

const QUEUED: Step<HolderMessage> = Step::Ready(HolderMessage::LinkQueued);

#[test]
fn a_link_frame_is_spooled_and_then_reported_queued() {
    let mut holder = Holder::new();
    let state = &mut holder.state;
    let first = state.link_connected("first").unwrap();
    let second = state.link_connected("second").unwrap();
    assert_eq!(state.next_for_link(first), Step::Wait);

    assert_eq!(state.link_message(second, &frame(b"b")), Step::Ready(()));
    assert_eq!(state.link_message(first, &frame(b"a")), Step::Ready(()));
    assert_eq!(
        spooled(state, "steady"),
        [
            Record::LinkFrame {
                link: second,
                bytes: b"b".to_vec()
            },
            Record::LinkFrame {
                link: first,
                bytes: b"a".to_vec()
            },
        ]
    );
    assert_eq!(state.next_for_link(first), QUEUED);
    assert_eq!(state.next_for_link(first), Step::Wait);
    assert_eq!(state.next_for_link(second), QUEUED);
}

#[test]
fn a_link_frame_that_cannot_be_spooled_is_refused() {
    let largest = vec![0; 8 * 1024 * 1024 - 8];
    let mut too_large = largest.clone();
    too_large.push(0);

    let mut holder = Holder::new();
    let state = &mut holder.state;
    let link = state.link_connected("shim").unwrap();
    assert_eq!(state.link_message(link, &frame(&largest)), Step::Ready(()));
    assert_eq!(state.link_message(link, &frame(&too_large)), Step::Stop);
    // The shim is still told about the frame before.
    assert_eq!(state.next_for_link(link), QUEUED);
    assert_eq!(state.next_for_link(link), Step::Close);

    let link = state.link_connected("next").unwrap();
    state.exited(ExitStatus::Code(0));
    assert_eq!(state.link_message(link, &frame(b"late")), Step::Stop);
    assert_eq!(state.next_for_link(link), Step::Close);
    let records = spooled(state, "steady");
    assert_eq!(records.len(), 2);
    assert!(matches!(records[1], Record::Exit { .. }));
}

#[test]
fn a_link_frame_the_spool_fails_to_append_is_refused() {
    let dir = TempDir::new("state");
    let path = dir.path().join("h.spool");
    // Every seq is used, so the spool can't append anything.
    let mut header = b"STEADSPL".to_vec();
    header.extend_from_slice(&1u32.to_be_bytes());
    header.extend_from_slice(&u64::MAX.to_be_bytes());
    std::fs::write(&path, header).unwrap();

    let mut state = HolderState::new(Spool::open(&path).unwrap());
    let link = state.link_connected("shim").unwrap();
    assert_eq!(state.link_message(link, &frame(b"a")), Step::Stop);
    assert_eq!(state.next_for_link(link), Step::Close);
}

#[test]
fn a_holder_that_is_ending_refuses_link_shims() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    let link = state.link_connected("shim").unwrap();
    state.link_message(link, &frame(b"a"));
    state.exited(ExitStatus::Code(0));
    assert_eq!(state.steady_message(conn, acknowledge(2)), Received::End);

    assert_eq!(state.link_connected("late"), None);
    assert_eq!(state.link_message(link, &frame(b"b")), Step::Stop);
    // What was queued is still sent, even once the holder has ended.
    state.end();
    assert_eq!(state.next_for_link(link), QUEUED);
    assert_eq!(state.next_for_link(link), Step::Close);
}

#[test]
fn a_link_shim_can_send_only_link_frames() {
    let from_steady = [
        ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: Role::LinkShim,
        },
        read_from(0),
        acknowledge(1),
        write_input("1"),
        KILL,
        reply(1, b"to itself"),
    ];
    for message in from_steady {
        let mut holder = Holder::new();
        let state = &mut holder.state;
        output(state, 1);
        let link = state.link_connected("shim").unwrap();
        assert_eq!(state.link_message(link, &message), Step::Stop);
        assert_eq!(state.next_for_link(link), Step::Close);
        assert_eq!(state.next_input(), Step::Wait);
        assert_eq!(spooled(state, "steady"), [stdout(b"x")]);
    }
}

#[test]
fn a_link_frame_waits_for_room_in_the_shims_queue() {
    let mut holder = Holder::new();
    let state = &mut holder.state;
    let link = state.link_connected("shim").unwrap();
    for _ in 0..64 {
        assert_eq!(state.link_message(link, &frame(b"a")), Step::Ready(()));
    }
    assert_eq!(state.link_message(link, &frame(b"b")), Step::Wait);
    assert_eq!(spooled(state, "steady").len(), 64);

    assert_eq!(state.next_for_link(link), QUEUED);
    assert_eq!(state.link_message(link, &frame(b"b")), Step::Ready(()));
    let records = spooled(state, "steady");
    assert_eq!(records.len(), 65);
    assert_eq!(
        records[64],
        Record::LinkFrame {
            link,
            bytes: b"b".to_vec()
        }
    );
    // A frame doesn't go on waiting for a shim that can't be written to.
    assert_eq!(state.link_message(link, &frame(b"c")), Step::Wait);
    state.link_closed(link);
    assert_eq!(state.link_message(link, &frame(b"c")), Step::Stop);
}

#[test]
fn a_link_frame_waiting_for_room_is_refused_once_the_exit_is_spooled() {
    let mut holder = Holder::new();
    let state = &mut holder.state;
    let link = state.link_connected("shim").unwrap();
    for _ in 0..64 {
        state.link_message(link, &frame(b"a"));
    }
    assert_eq!(state.link_message(link, &frame(b"b")), Step::Wait);
    state.exited(ExitStatus::Code(0));
    assert_eq!(state.link_message(link, &frame(b"b")), Step::Stop);
}

#[test]
fn a_reply_reaches_only_the_link_it_names() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    let first = state.link_connected("first").unwrap();
    let second = state.link_connected("second").unwrap();
    assert_eq!(
        state.steady_message(conn, reply(second, b"hi")),
        Received::Continue
    );
    assert_eq!(state.next_for_link(first), Step::Wait);
    assert_eq!(state.next_for_link(second), relayed(b"hi"));
}

#[test]
fn a_replaced_connection_cannot_reply_to_a_link_shim() {
    let mut holder = Holder::new();
    let old = holder.steady();
    holder.steady();
    let state = &mut holder.state;
    let link = state.link_connected("shim").unwrap();
    assert_eq!(
        state.steady_message(old, reply(link, b"hi")),
        Received::Stop
    );
    assert_eq!(state.next_for_link(link), Step::Wait);
}

#[test]
fn a_link_shim_too_far_behind_for_a_reply_is_disconnected() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    let link = state.link_connected("shim").unwrap();
    for _ in 0..64 {
        assert_eq!(
            state.steady_message(conn, reply(link, b"a")),
            Received::Continue
        );
    }
    assert_eq!(
        state.steady_message(conn, reply(link, b"b")),
        Received::CloseLink("shim")
    );
    assert_eq!(state.next_for_link(link), Step::Close);
    assert_eq!(state.link_message(link, &frame(b"c")), Step::Stop);
    // Steady's connection carries on, and its next reply is dropped.
    assert_eq!(
        state.steady_message(conn, reply(link, b"d")),
        Received::Continue
    );
}

#[test]
fn a_link_that_left_is_sent_what_is_queued_and_no_late_reply() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    let link = state.link_connected("shim").unwrap();
    state.link_message(link, &frame(b"a"));
    state.steady_message(conn, reply(link, b"in time"));
    state.link_left(link);
    assert_eq!(
        state.steady_message(conn, reply(link, b"too late")),
        Received::Continue
    );
    assert_eq!(state.link_message(link, &frame(b"b")), Step::Stop);

    assert_eq!(state.next_for_link(link), QUEUED);
    assert_eq!(state.next_for_link(link), relayed(b"in time"));
    assert_eq!(state.next_for_link(link), Step::Close);
}

#[test]
fn a_link_that_closed_is_sent_nothing_more() {
    let mut holder = Holder::new();
    let conn = holder.steady();
    let state = &mut holder.state;
    let link = state.link_connected("shim").unwrap();
    state.link_message(link, &frame(b"a"));
    state.link_closed(link);
    assert_eq!(state.next_for_link(link), Step::Close);
    assert_eq!(
        state.steady_message(conn, reply(link, b"too late")),
        Received::Continue
    );
    // Its id is not used again.
    assert_ne!(state.link_connected("next"), Some(link));
}
