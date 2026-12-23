//! The spool through its public API: what a holder appends, and what Steady reads back.

mod support;

use stead_holder::spool::{
    CommandId, ExitStatus, OutputStream, Record, Spool, SpoolError, SpooledRecord,
};
use support::TempDir;

fn sample_records() -> Vec<Record> {
    vec![
        Record::Output {
            stream: OutputStream::Stdout,
            bytes: b"hello\n".to_vec(),
        },
        Record::Output {
            stream: OutputStream::Stderr,
            bytes: b"warning\n".to_vec(),
        },
        Record::InputWritten {
            command_id: CommandId::new("cmd-01"),
        },
        Record::Output {
            stream: OutputStream::Stdout,
            bytes: Vec::new(),
        },
        Record::Exit {
            status: ExitStatus::Code(3),
        },
    ]
}

#[test]
fn records_round_trip_with_monotonic_seqs() {
    let dir = TempDir::new("round-trip");
    let path = dir.path().join("h.spool");
    let mut spool = Spool::create(&path).unwrap();
    for (i, record) in sample_records().into_iter().enumerate() {
        assert_eq!(spool.append(&record).unwrap(), i as u64 + 1);
    }
    let read = spool.read_from(0, usize::MAX).unwrap();
    let seqs: Vec<u64> = read.iter().map(|r| r.seq).collect();
    assert_eq!(seqs, [1, 2, 3, 4, 5]);
    let records: Vec<Record> = read.into_iter().map(|r| r.record).collect();
    assert_eq!(records, sample_records());
}

fn stdout(bytes: &[u8]) -> Record {
    Record::Output {
        stream: OutputStream::Stdout,
        bytes: bytes.to_vec(),
    }
}

fn seqs(records: &[SpooledRecord]) -> Vec<u64> {
    records.iter().map(|r| r.seq).collect()
}

#[test]
fn the_v1_file_layout_is_frozen() {
    let dir = TempDir::new("golden");
    let path = dir.path().join("h.spool");
    let mut spool = Spool::create(&path).unwrap();
    spool.append(&stdout(b"hi")).unwrap();
    spool
        .append(&Record::Exit {
            status: ExitStatus::Signal(9),
        })
        .unwrap();
    drop(spool);

    #[rustfmt::skip]
    let expected: &[u8] = &[
        // Header: magic, format version 1, acknowledged seq 0.
        b'S', b'T', b'E', b'A', b'D', b'S', b'P', b'L',
        0, 0, 0, 1,
        0, 0, 0, 0, 0, 0, 0, 0,
        // Seq 1: stdout "hi". Length 15, CRC-32, kind 1, seq, payload.
        0, 0, 0, 15,
        0x32, 0x81, 0x3c, 0x48,
        1,
        0, 0, 0, 0, 0, 0, 0, 1,
        b'h', b'i',
        // Seq 2: exit, killed by signal 9.
        0, 0, 0, 18,
        0xc1, 0x63, 0xc6, 0xc3,
        4,
        0, 0, 0, 0, 0, 0, 0, 2,
        1, 0, 0, 0, 9,
    ];
    assert_eq!(std::fs::read(&path).unwrap(), expected);
}

#[test]
fn a_link_frame_record_has_a_fixed_layout() {
    let dir = TempDir::new("golden-link");
    let path = dir.path().join("h.spool");
    let mut spool = Spool::create(&path).unwrap();
    let frame = Record::LinkFrame {
        link: 7,
        bytes: b"hi".to_vec(),
    };
    spool.append(&frame).unwrap();
    drop(spool);

    #[rustfmt::skip]
    let expected: &[u8] = &[
        // Seq 1: a link frame. Length 23, CRC-32, kind 5, seq, link id 7, frame.
        0, 0, 0, 23,
        0xb9, 0x09, 0xb5, 0xc3,
        5,
        0, 0, 0, 0, 0, 0, 0, 1,
        0, 0, 0, 0, 0, 0, 0, 7,
        b'h', b'i',
    ];
    assert_eq!(std::fs::read(&path).unwrap()[20..], *expected);
    let mut spool = Spool::open(&path).unwrap();
    assert_eq!(spool.read_from(0, usize::MAX).unwrap()[0].record, frame);
}

#[test]
fn a_reopened_spool_keeps_its_records_and_seqs() {
    let dir = TempDir::new("reopen");
    let path = dir.path().join("h.spool");
    let mut spool = Spool::create(&path).unwrap();
    spool.append(&stdout(b"a")).unwrap();
    spool.append(&stdout(b"b")).unwrap();
    spool.sync().unwrap();
    drop(spool);

    let mut spool = Spool::open(&path).unwrap();
    assert_eq!(spool.dropped_tail_bytes(), 0);
    assert_eq!(spool.last_seq(), 2);
    assert_eq!(spool.append(&stdout(b"c")).unwrap(), 3);
    let read = spool.read_from(0, usize::MAX).unwrap();
    assert_eq!(seqs(&read), [1, 2, 3]);
    assert_eq!(read[2].record, stdout(b"c"));
}

#[test]
fn create_refuses_an_existing_file() {
    let dir = TempDir::new("exists");
    let path = dir.path().join("h.spool");
    Spool::create(&path).unwrap();
    assert!(matches!(
        Spool::create(&path),
        Err(SpoolError::Io(err)) if err.kind() == std::io::ErrorKind::AlreadyExists
    ));
}

#[test]
fn open_refuses_a_file_that_is_not_a_spool() {
    let dir = TempDir::new("not-a-spool");
    let path = dir.path().join("h.spool");
    std::fs::write(&path, b"hello, world, this is not a spool").unwrap();
    assert!(matches!(Spool::open(&path), Err(SpoolError::NotASpool)));
    std::fs::write(&path, b"STEAD").unwrap();
    assert!(matches!(Spool::open(&path), Err(SpoolError::NotASpool)));
}

#[test]
fn open_refuses_a_newer_format_version() {
    let dir = TempDir::new("version");
    let path = dir.path().join("h.spool");
    let mut bytes = b"STEADSPL".to_vec();
    bytes.extend_from_slice(&2u32.to_be_bytes());
    bytes.extend_from_slice(&0u64.to_be_bytes());
    std::fs::write(&path, bytes).unwrap();
    assert!(matches!(
        Spool::open(&path),
        Err(SpoolError::UnsupportedFormat { version: 2 })
    ));
}

#[test]
fn records_of_unknown_kinds_drain_unchanged() {
    let dir = TempDir::new("unknown-kind");
    let path = dir.path().join("h.spool");
    let mut spool = Spool::create(&path).unwrap();
    let later = Record::Unknown {
        kind: 200,
        payload: b"a newer holder's record".to_vec(),
    };
    spool.append(&later).unwrap();
    spool.append(&stdout(b"after")).unwrap();
    drop(spool);

    let mut spool = Spool::open(&path).unwrap();
    let read = spool.read_from(0, usize::MAX).unwrap();
    assert_eq!(read[0].record, later);
    assert_eq!(read[1].record, stdout(b"after"));
}

/// A spool with records "1" to "n" on stdout, closed, and its file's length after each one.
fn spool_with(path: &std::path::Path, n: u8) -> Vec<u64> {
    let mut spool = Spool::create(path).unwrap();
    let mut lens = Vec::new();
    for i in 1..=n {
        spool.append(&stdout(&[b'0' + i])).unwrap();
        lens.push(std::fs::metadata(path).unwrap().len());
    }
    lens
}

#[test]
fn a_torn_last_record_is_dropped_at_every_cut() {
    let dir = TempDir::new("torn");
    let path = dir.path().join("h.spool");
    let lens = spool_with(&path, 3);
    let whole = std::fs::read(&path).unwrap();
    // Cut the file at every byte inside the last record, as a crash mid-write would.
    for cut in lens[1]..lens[2] {
        std::fs::write(&path, &whole[..cut as usize]).unwrap();
        let mut spool = Spool::open(&path).unwrap();
        assert_eq!(spool.dropped_tail_bytes(), cut - lens[1], "cut at {cut}");
        assert_eq!(spool.last_seq(), 2);
        assert_eq!(seqs(&spool.read_from(0, usize::MAX).unwrap()), [1, 2]);
        // The torn bytes are gone, so the next record lands where the torn one started.
        assert_eq!(spool.append(&stdout(b"x")).unwrap(), 3);
        drop(spool);
        let mut spool = Spool::open(&path).unwrap();
        assert_eq!(spool.dropped_tail_bytes(), 0);
        assert_eq!(
            spool.read_from(2, usize::MAX).unwrap(),
            [SpooledRecord {
                seq: 3,
                record: stdout(b"x")
            }]
        );
    }
}

#[test]
fn a_corrupted_last_record_is_dropped() {
    let dir = TempDir::new("corrupt");
    let path = dir.path().join("h.spool");
    let lens = spool_with(&path, 3);
    let mut bytes = std::fs::read(&path).unwrap();
    // Flip the last payload byte, so the record is whole but fails its CRC.
    *bytes.last_mut().unwrap() ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();
    let mut spool = Spool::open(&path).unwrap();
    assert_eq!(spool.dropped_tail_bytes(), lens[2] - lens[1]);
    assert_eq!(seqs(&spool.read_from(0, usize::MAX).unwrap()), [1, 2]);
}

#[test]
fn a_zero_filled_tail_is_dropped() {
    let dir = TempDir::new("zeros");
    let path = dir.path().join("h.spool");
    spool_with(&path, 2);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.extend_from_slice(&[0; 64]);
    std::fs::write(&path, &bytes).unwrap();
    let mut spool = Spool::open(&path).unwrap();
    assert_eq!(spool.dropped_tail_bytes(), 64);
    assert_eq!(seqs(&spool.read_from(0, usize::MAX).unwrap()), [1, 2]);
}

#[test]
fn acknowledging_truncates_and_keeps_seqs_monotonic() {
    let dir = TempDir::new("ack");
    let path = dir.path().join("h.spool");
    spool_with(&path, 4);
    let full_len = std::fs::metadata(&path).unwrap().len();
    let mut spool = Spool::open(&path).unwrap();

    spool.acknowledge(2).unwrap();
    assert_eq!(spool.acknowledged(), 2);
    assert!(std::fs::metadata(&path).unwrap().len() < full_len);
    let read = spool.read_from(2, usize::MAX).unwrap();
    assert_eq!(seqs(&read), [3, 4]);
    assert_eq!(read[0].record, stdout(b"3"));

    // Appends after a truncation keep counting, and a reopen sees the same spool.
    assert_eq!(spool.append(&stdout(b"5")).unwrap(), 5);
    drop(spool);
    let mut spool = Spool::open(&path).unwrap();
    assert_eq!(spool.acknowledged(), 2);
    assert_eq!(seqs(&spool.read_from(2, usize::MAX).unwrap()), [3, 4, 5]);

    // Acknowledging everything leaves an empty spool that still remembers its seqs.
    spool.acknowledge(5).unwrap();
    assert_eq!(spool.read_from(5, usize::MAX).unwrap(), []);
    drop(spool);
    let mut spool = Spool::open(&path).unwrap();
    assert_eq!(spool.last_seq(), 5);
    assert_eq!(spool.append(&stdout(b"6")).unwrap(), 6);
    assert_eq!(seqs(&spool.read_from(5, usize::MAX).unwrap()), [6]);
}

#[test]
fn acknowledging_again_or_older_does_nothing() {
    let dir = TempDir::new("ack-again");
    let path = dir.path().join("h.spool");
    spool_with(&path, 3);
    let mut spool = Spool::open(&path).unwrap();
    spool.acknowledge(2).unwrap();
    spool.acknowledge(2).unwrap();
    spool.acknowledge(1).unwrap();
    spool.acknowledge(0).unwrap();
    assert_eq!(spool.acknowledged(), 2);
    assert_eq!(seqs(&spool.read_from(2, usize::MAX).unwrap()), [3]);
}

#[test]
fn acknowledging_past_the_last_seq_is_refused() {
    let dir = TempDir::new("ack-ahead");
    let path = dir.path().join("h.spool");
    spool_with(&path, 2);
    let mut spool = Spool::open(&path).unwrap();
    assert!(matches!(
        spool.acknowledge(3),
        Err(SpoolError::AckAhead { seq: 3, last: 2 })
    ));
    assert_eq!(spool.acknowledged(), 0);
}

#[test]
fn a_leftover_compaction_file_is_ignored() {
    let dir = TempDir::new("leftover");
    let path = dir.path().join("h.spool");
    spool_with(&path, 2);
    // A crash during a compaction leaves its temporary file next to the spool.
    std::fs::write(dir.path().join("h.spool.tmp"), b"STEADSPL junk").unwrap();
    let mut spool = Spool::open(&path).unwrap();
    assert_eq!(seqs(&spool.read_from(0, usize::MAX).unwrap()), [1, 2]);
    spool.acknowledge(1).unwrap();
    drop(spool);
    let mut spool = Spool::open(&path).unwrap();
    assert_eq!(seqs(&spool.read_from(1, usize::MAX).unwrap()), [2]);
}

#[test]
fn reading_pages_from_a_cursor_without_gaps_or_duplicates() {
    let dir = TempDir::new("pages");
    let path = dir.path().join("h.spool");
    spool_with(&path, 7);
    let mut spool = Spool::open(&path).unwrap();
    let mut cursor = 0;
    let mut seen = Vec::new();
    loop {
        let page = spool.read_from(cursor, 3).unwrap();
        let Some(last) = page.last() else { break };
        cursor = last.seq;
        seen.extend(seqs(&page));
    }
    assert_eq!(seen, [1, 2, 3, 4, 5, 6, 7]);
    assert_eq!(spool.read_from(4, 0).unwrap(), []);
}

#[test]
fn cursors_outside_the_spool_are_refused() {
    let dir = TempDir::new("bounds");
    let path = dir.path().join("h.spool");
    spool_with(&path, 4);
    let mut spool = Spool::open(&path).unwrap();
    spool.acknowledge(2).unwrap();
    assert!(matches!(
        spool.read_from(1, usize::MAX),
        Err(SpoolError::CursorBehind {
            cursor: 1,
            acknowledged: 2
        })
    ));
    assert!(matches!(
        spool.read_from(5, usize::MAX),
        Err(SpoolError::CursorAhead { cursor: 5, last: 4 })
    ));
    // Both ends of the range are fine.
    assert_eq!(seqs(&spool.read_from(2, usize::MAX).unwrap()), [3, 4]);
    assert_eq!(spool.read_from(4, usize::MAX).unwrap(), []);
}

#[test]
fn an_oversized_record_is_refused() {
    let dir = TempDir::new("oversized");
    let path = dir.path().join("h.spool");
    let mut spool = Spool::create(&path).unwrap();
    let len = stead_holder::spool::MAX_RECORD_PAYLOAD_LEN + 1;
    assert!(matches!(
        spool.append(&stdout(&vec![0; len])),
        Err(SpoolError::RecordTooLarge { len: l }) if l == len
    ));
    assert_eq!(spool.append(&stdout(b"ok")).unwrap(), 1);
}

#[test]
fn a_spool_open_elsewhere_is_locked() {
    let dir = TempDir::new("locked");
    let path = dir.path().join("h.spool");
    let mut holder = Spool::create(&path).unwrap();
    assert!(matches!(Spool::open(&path), Err(SpoolError::Locked)));
    holder.append(&stdout(b"1")).unwrap();
    // The lock follows the spool into the file a compaction renames into place.
    holder.acknowledge(1).unwrap();
    assert!(matches!(Spool::open(&path), Err(SpoolError::Locked)));
    drop(holder);
    assert_eq!(Spool::open(&path).unwrap().acknowledged(), 1);
}

#[test]
fn an_unknown_record_with_a_known_kind_is_refused() {
    let dir = TempDir::new("known-kind");
    let path = dir.path().join("h.spool");
    let mut spool = Spool::create(&path).unwrap();
    for kind in 1..=5 {
        let record = Record::Unknown {
            kind,
            payload: Vec::new(),
        };
        assert!(matches!(
            spool.append(&record),
            Err(SpoolError::KnownKind { kind: k }) if k == kind
        ));
    }
    assert_eq!(spool.last_seq(), 0);
}

#[test]
fn a_corrupt_acknowledged_seq_cannot_overflow() {
    let dir = TempDir::new("overflow");
    let path = dir.path().join("h.spool");
    let mut bytes = b"STEADSPL".to_vec();
    bytes.extend_from_slice(&1u32.to_be_bytes());
    bytes.extend_from_slice(&u64::MAX.to_be_bytes());
    // A record claiming seq 0, which would come after u64::MAX if seqs wrapped.
    let body = [&[1u8][..], &0u64.to_be_bytes(), b"x"].concat();
    bytes.extend_from_slice(&u32::try_from(body.len() + 4).unwrap().to_be_bytes());
    // Its CRC-32 is valid, so only the seq order can reject it.
    bytes.extend_from_slice(&0x5296_fa46u32.to_be_bytes());
    bytes.extend_from_slice(&body);
    std::fs::write(&path, &bytes).unwrap();
    let mut spool = Spool::open(&path).unwrap();
    assert_eq!(spool.dropped_tail_bytes(), 18);
    assert_eq!(spool.last_seq(), u64::MAX);
    assert!(matches!(
        spool.append(&stdout(b"x")),
        Err(SpoolError::Io(_))
    ));
}
