//! The spool: an append-only file of the records a holder produced, which Steady reads from
//! a cursor and acknowledges (ADR 0007).
//!
//! # Format, version 1 (frozen from M1)
//!
//! The format is versioned apart from the holder protocol, and version 1 never changes, so
//! any later Steady can drain an older holder's spool. All integers are big-endian.
//!
//! The file starts with a 20-byte header:
//!
//! | Bytes | Field |
//! |---|---|
//! | 8 | the magic, `STEADSPL` |
//! | 4 | the format version, a u32: `1` |
//! | 8 | the acknowledged seq, a u64: every record up to it was acknowledged and removed |
//!
//! Records follow, one after the other:
//!
//! | Bytes | Field |
//! |---|---|
//! | 4 | the length, a u32 counting every byte after it |
//! | 4 | a CRC-32 (IEEE) of the kind, the seq and the payload |
//! | 1 | the kind |
//! | 8 | the holder seq, a u64: the acknowledged seq plus the record's position, from 1 |
//! | the rest | the payload |
//!
//! The kinds and their payloads:
//!
//! | Kind | Record | Payload |
//! |---|---|---|
//! | 1 | stdout output | the bytes |
//! | 2 | stderr output | the bytes |
//! | 3 | `input_written` | Steady's command id, UTF-8 |
//! | 4 | `exit` | a u8, `0` for an exit code or `1` for a signal, then that number as an i32 |
//! | 5 | a link frame | the link id, a u64, then the frame's bytes |
//!
//! A reader keeps a record of a kind it doesn't know as [`Record::Unknown`] rather than
//! failing, so a newer holder's record kinds still drain.
//!
//! # Crash safety
//!
//! The holder only ever appends, one whole record per write. A crash can leave a torn last
//! record, which [`Spool::open`] drops: it keeps every record up to the first one that is
//! incomplete, fails its CRC or breaks the seq order, and truncates the file there. Removing
//! acknowledged records rewrites the unacknowledged tail into a new file and renames it over
//! the old one, so a crash at any point leaves either the old spool or the new one.

use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// A holder seq: the position of a record in a holder's spool, counting from 1.
///
/// A cursor is a seq too: the last record its reader has, or 0 for none.
pub type Seq = u64;

/// The holder's id for one link shim's connection, unique within its spool and counting
/// from 1.
pub type LinkId = u64;

/// The spool format version this build writes and reads.
pub const SPOOL_FORMAT_VERSION: u32 = 1;

/// The largest payload one record may carry: 8 MiB.
///
/// It leaves room for a record to travel in one holder protocol frame.
pub const MAX_RECORD_PAYLOAD_LEN: usize = 8 * 1024 * 1024;

/// The largest link frame a record may carry: the record's payload less its link id.
pub const MAX_LINK_FRAME_LEN: usize = MAX_RECORD_PAYLOAD_LEN - 8;

const MAGIC: [u8; 8] = *b"STEADSPL";
const HEADER_LEN: u64 = 20;
/// The u32 length that starts every record.
const LEN_PREFIX_LEN: usize = 4;
/// The CRC-32 that starts every record's body.
const CRC_LEN: usize = 4;
/// The CRC, kind and seq that every record's length counts before its payload.
const RECORD_FIXED_LEN: usize = CRC_LEN + 1 + 8;

const KIND_STDOUT: u8 = 1;
const KIND_STDERR: u8 = 2;
const KIND_INPUT_WRITTEN: u8 = 3;
const KIND_EXIT: u8 = 4;
const KIND_LINK_FRAME: u8 = 5;

const EXIT_CODE: u8 = 0;
const EXIT_SIGNAL: u8 = 1;

/// Steady's id for one input command, which the holder writes to the child once.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CommandId(String);

impl CommandId {
    /// A command id from Steady's string form.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The id's string form.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CommandId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Which of the child's output pipes a chunk came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OutputStream {
    /// The child's stdout.
    Stdout,
    /// The child's stderr.
    Stderr,
}

/// How the child ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ExitStatus {
    /// It exited with this code.
    Code(i32),
    /// A signal with this number, as the holder's platform numbers it, killed it.
    Signal(i32),
}

/// One record in a holder's spool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// A chunk the child wrote to one of its output pipes.
    Output {
        /// The pipe it came from.
        stream: OutputStream,
        /// The bytes, as the child wrote them.
        bytes: Vec<u8>,
    },
    /// The holder wrote this command's input to the child.
    InputWritten {
        /// Steady's id for the command.
        command_id: CommandId,
    },
    /// The holder reaped the child.
    Exit {
        /// How the child ended.
        status: ExitStatus,
    },
    /// A frame a link shim sent the holder, for Steady.
    LinkFrame {
        /// The shim's connection, which Steady's reply names.
        link: LinkId,
        /// The frame, which the holder never looks into.
        bytes: Vec<u8>,
    },
    /// A record of a kind this build doesn't know, such as one a newer holder spools, kept
    /// as it was spooled. Appending one writes its kind and payload unchanged, and refuses the
    /// kinds this build knows.
    Unknown {
        /// The record's kind byte.
        kind: u8,
        /// The record's payload.
        payload: Vec<u8>,
    },
}

impl Record {
    /// The record's kind byte.
    pub(crate) fn kind(&self) -> u8 {
        match self {
            Self::Output {
                stream: OutputStream::Stdout,
                ..
            } => KIND_STDOUT,
            Self::Output {
                stream: OutputStream::Stderr,
                ..
            } => KIND_STDERR,
            Self::InputWritten { .. } => KIND_INPUT_WRITTEN,
            Self::Exit { .. } => KIND_EXIT,
            Self::LinkFrame { .. } => KIND_LINK_FRAME,
            Self::Unknown { kind, .. } => *kind,
        }
    }

    /// Appends the record's payload to `out`.
    pub(crate) fn encode_payload(&self, out: &mut Vec<u8>) {
        match self {
            Self::Output { bytes, .. } => out.extend_from_slice(bytes),
            Self::InputWritten { command_id } => out.extend_from_slice(command_id.0.as_bytes()),
            Self::Exit { status } => {
                let (tag, number) = match status {
                    ExitStatus::Code(code) => (EXIT_CODE, code),
                    ExitStatus::Signal(signal) => (EXIT_SIGNAL, signal),
                };
                out.push(tag);
                out.extend_from_slice(&number.to_be_bytes());
            }
            Self::LinkFrame { link, bytes } => {
                out.extend_from_slice(&link.to_be_bytes());
                out.extend_from_slice(bytes);
            }
            Self::Unknown { payload, .. } => out.extend_from_slice(payload),
        }
    }

    /// Decodes a record from its kind and payload, or says what is wrong with the payload.
    pub(crate) fn decode(kind: u8, payload: &[u8]) -> Result<Self, String> {
        Ok(match kind {
            KIND_STDOUT => Self::Output {
                stream: OutputStream::Stdout,
                bytes: payload.to_vec(),
            },
            KIND_STDERR => Self::Output {
                stream: OutputStream::Stderr,
                bytes: payload.to_vec(),
            },
            KIND_INPUT_WRITTEN => {
                let id = std::str::from_utf8(payload)
                    .map_err(|_| "input_written command id is not UTF-8".to_owned())?;
                Self::InputWritten {
                    command_id: CommandId::new(id),
                }
            }
            KIND_EXIT => {
                let Some((&tag, number)) = payload.split_first() else {
                    return Err("exit record is empty".to_owned());
                };
                let number: [u8; 4] = number
                    .try_into()
                    .map_err(|_| format!("exit record is {} bytes, not 5", payload.len()))?;
                let number = i32::from_be_bytes(number);
                let status = match tag {
                    EXIT_CODE => ExitStatus::Code(number),
                    EXIT_SIGNAL => ExitStatus::Signal(number),
                    other => return Err(format!("exit status tag {other} is unknown")),
                };
                Self::Exit { status }
            }
            KIND_LINK_FRAME => {
                let Some((link, bytes)) = payload.split_first_chunk::<8>() else {
                    return Err("link frame record is shorter than its link id".to_owned());
                };
                Self::LinkFrame {
                    link: LinkId::from_be_bytes(*link),
                    bytes: bytes.to_vec(),
                }
            }
            kind => Self::Unknown {
                kind,
                payload: payload.to_vec(),
            },
        })
    }
}

/// A record with its holder seq.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpooledRecord {
    /// The record's holder seq.
    pub seq: Seq,
    /// The record.
    pub record: Record,
}

/// Why a spool operation failed.
#[derive(Debug)]
pub enum SpoolError {
    /// Reading or writing the file failed.
    Io(io::Error),
    /// The file doesn't start with a spool header.
    NotASpool,
    /// The file is a spool of a format version this build can't read.
    UnsupportedFormat {
        /// The file's format version.
        version: u32,
    },
    /// Another open [`Spool`], in this process or another, holds the file's lock.
    Locked,
    /// A [`Record::Unknown`] to append has the kind of a record this build knows.
    KnownKind {
        /// The kind byte.
        kind: u8,
    },
    /// A record's payload is longer than [`MAX_RECORD_PAYLOAD_LEN`].
    RecordTooLarge {
        /// The payload's length in bytes.
        len: usize,
    },
    /// The cursor is before the acknowledged seq, so records after it were removed.
    CursorBehind {
        /// The cursor asked for.
        cursor: Seq,
        /// The spool's acknowledged seq.
        acknowledged: Seq,
    },
    /// The cursor is past the last record.
    CursorAhead {
        /// The cursor asked for.
        cursor: Seq,
        /// The last record's seq, or the acknowledged seq when no record is left.
        last: Seq,
    },
    /// The seq to acknowledge is past the last record.
    AckAhead {
        /// The seq asked for.
        seq: Seq,
        /// The last record's seq, or the acknowledged seq when no record is left.
        last: Seq,
    },
    /// A record passed its CRC but its payload doesn't fit its kind.
    MalformedRecord {
        /// The record's seq.
        seq: Seq,
        /// What is wrong with it.
        detail: String,
    },
}

impl fmt::Display for SpoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "spool I/O failed: {err}"),
            Self::NotASpool => f.write_str("the file is not a spool"),
            Self::UnsupportedFormat { version } => write!(
                f,
                "spool format {version} is unsupported (this build reads {SPOOL_FORMAT_VERSION})"
            ),
            Self::Locked => f.write_str("another open spool holds the file's lock"),
            Self::KnownKind { kind } => {
                write!(f, "kind {kind} is a known record kind, not an unknown one")
            }
            Self::RecordTooLarge { len } => write!(
                f,
                "record payload of {len} bytes is over the {MAX_RECORD_PAYLOAD_LEN}-byte limit"
            ),
            Self::CursorBehind {
                cursor,
                acknowledged,
            } => write!(
                f,
                "cursor {cursor} is before the acknowledged seq {acknowledged}"
            ),
            Self::CursorAhead { cursor, last } => {
                write!(f, "cursor {cursor} is past the last seq {last}")
            }
            Self::AckAhead { seq, last } => {
                write!(f, "cannot acknowledge {seq}, past the last seq {last}")
            }
            Self::MalformedRecord { seq, detail } => {
                write!(f, "record {seq} is malformed: {detail}")
            }
        }
    }
}

impl std::error::Error for SpoolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for SpoolError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// An open spool file.
///
/// The holder [`append`](Spool::append)s to it. Steady [`read_from`](Spool::read_from)s a
/// cursor and [`acknowledge`](Spool::acknowledge)s what it committed, through the holder
/// protocol, or by opening the file itself to drain a holder that is gone.
///
/// An open spool holds an exclusive lock on its file, so a second [`open`](Spool::open),
/// such as Steady's while the holder still runs, fails with [`SpoolError::Locked`] rather
/// than race the holder.
#[derive(Debug)]
pub struct Spool {
    path: PathBuf,
    file: File,
    acknowledged: Seq,
    /// The file offset of each record left, the first being seq `acknowledged + 1`.
    offsets: Vec<u64>,
    /// The file offset just past the last record.
    end: u64,
    dropped_tail_bytes: u64,
}

impl Spool {
    /// Creates a new, empty spool at `path`. Fails if a file is already there.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, SpoolError> {
        let path = path.as_ref().to_path_buf();
        let (tmp, file) = write_replacement(&path, 0, |_| Ok(()))?;
        // A hard link, unlike a rename, refuses to replace a file that is already there.
        let linked = fs::hard_link(&tmp, &path);
        let _ = fs::remove_file(&tmp);
        linked?;
        sync_parent(&path)?;
        Ok(Self {
            path,
            file,
            acknowledged: 0,
            offsets: Vec::new(),
            end: HEADER_LEN,
            dropped_tail_bytes: 0,
        })
    }

    /// Opens an existing spool, dropping a torn tail that a crash left.
    ///
    /// Every record up to the first one that is incomplete, fails its CRC or breaks the seq
    /// order is kept, and the file is truncated there.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SpoolError> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new().read(true).write(true).open(&path)?;
        lock(&file)?;
        let file_len = file.metadata()?.len();

        let mut reader = BufReader::new(&file);
        let mut header = [0; HEADER_LEN as usize];
        if !read_full(&mut reader, &mut header)? || header[..8] != MAGIC {
            return Err(SpoolError::NotASpool);
        }
        let version = u32::from_be_bytes(header[8..12].try_into().expect("4 bytes"));
        if version != SPOOL_FORMAT_VERSION {
            return Err(SpoolError::UnsupportedFormat { version });
        }
        let acknowledged = u64::from_be_bytes(header[12..20].try_into().expect("8 bytes"));

        let mut offsets = Vec::new();
        let mut end = HEADER_LEN;
        let mut body = Vec::new();
        loop {
            let mut len = [0; LEN_PREFIX_LEN];
            if !read_full(&mut reader, &mut len)? {
                break;
            }
            let len = u32::from_be_bytes(len) as usize;
            if len < RECORD_FIXED_LEN || len - RECORD_FIXED_LEN > MAX_RECORD_PAYLOAD_LEN {
                break;
            }
            body.resize(len, 0);
            if !read_full(&mut reader, &mut body)? {
                break;
            }
            let (crc, _, seq, _) = split_body(&body);
            if crc32(&body[CRC_LEN..]) != crc {
                break;
            }
            if acknowledged.checked_add(offsets.len() as u64 + 1) != Some(seq) {
                break;
            }
            offsets.push(end);
            end += (LEN_PREFIX_LEN + len) as u64;
        }
        drop(reader);

        let dropped_tail_bytes = file_len - end;
        if dropped_tail_bytes > 0 {
            file.set_len(end)?;
            file.sync_all()?;
        }
        Ok(Self {
            path,
            file,
            acknowledged,
            offsets,
            end,
            dropped_tail_bytes,
        })
    }

    /// Appends a record and returns its seq.
    ///
    /// The record is written in one piece, but not synced: call [`sync`](Spool::sync) to
    /// make it survive a power loss as well as a crash.
    pub fn append(&mut self, record: &Record) -> Result<Seq, SpoolError> {
        if let Record::Unknown { kind, .. } = record
            && (KIND_STDOUT..=KIND_LINK_FRAME).contains(kind)
        {
            return Err(SpoolError::KnownKind { kind: *kind });
        }
        let seq = self
            .last_seq()
            .checked_add(1)
            .ok_or_else(|| io::Error::other("the spool has run out of seqs"))?;
        let mut frame = vec![0; LEN_PREFIX_LEN + CRC_LEN];
        frame.push(record.kind());
        frame.extend_from_slice(&seq.to_be_bytes());
        record.encode_payload(&mut frame);
        let payload_len = frame.len() - LEN_PREFIX_LEN - RECORD_FIXED_LEN;
        if payload_len > MAX_RECORD_PAYLOAD_LEN {
            return Err(SpoolError::RecordTooLarge { len: payload_len });
        }
        let len = u32::try_from(frame.len() - LEN_PREFIX_LEN).expect("bounded");
        frame[..LEN_PREFIX_LEN].copy_from_slice(&len.to_be_bytes());
        let crc = crc32(&frame[LEN_PREFIX_LEN + CRC_LEN..]);
        frame[LEN_PREFIX_LEN..LEN_PREFIX_LEN + CRC_LEN].copy_from_slice(&crc.to_be_bytes());

        self.file.seek(SeekFrom::Start(self.end))?;
        if let Err(err) = self.file.write_all(&frame) {
            // Don't leave a torn record for the next append to land after.
            let _ = self.file.set_len(self.end);
            return Err(err.into());
        }
        self.offsets.push(self.end);
        self.end += frame.len() as u64;
        Ok(seq)
    }

    /// Flushes every appended record to the disk.
    pub fn sync(&mut self) -> Result<(), SpoolError> {
        self.file.sync_data()?;
        Ok(())
    }

    /// The seq up to which every record was acknowledged and removed, or 0.
    pub fn acknowledged(&self) -> Seq {
        self.acknowledged
    }

    /// The last record's seq, or [`acknowledged`](Spool::acknowledged) when none is left.
    pub fn last_seq(&self) -> Seq {
        self.acknowledged + self.offsets.len() as u64
    }

    /// How many bytes of torn tail [`open`](Spool::open) dropped.
    pub fn dropped_tail_bytes(&self) -> u64 {
        self.dropped_tail_bytes
    }

    /// Reads up to `max_records` records after `cursor`, in seq order.
    ///
    /// The cursor must be from the acknowledged seq to the last seq. Reading at the last seq
    /// returns nothing.
    pub fn read_from(
        &mut self,
        cursor: Seq,
        max_records: usize,
    ) -> Result<Vec<SpooledRecord>, SpoolError> {
        if cursor < self.acknowledged {
            return Err(SpoolError::CursorBehind {
                cursor,
                acknowledged: self.acknowledged,
            });
        }
        let last = self.last_seq();
        if cursor > last {
            return Err(SpoolError::CursorAhead { cursor, last });
        }
        let first = usize::try_from(cursor - self.acknowledged).expect("an index");
        let stop = first.saturating_add(max_records).min(self.offsets.len());
        if first == stop {
            return Ok(Vec::new());
        }
        let from = self.offsets[first];
        let to = self.offsets.get(stop).copied().unwrap_or(self.end);
        let mut bytes = vec![0; usize::try_from(to - from).expect("fits in memory")];
        self.file.seek(SeekFrom::Start(from))?;
        self.file.read_exact(&mut bytes)?;

        let mut records = Vec::with_capacity(stop - first);
        let mut rest = bytes.as_slice();
        while let Some((len, after)) = rest.split_first_chunk::<LEN_PREFIX_LEN>() {
            let (body, next) = after.split_at(u32::from_be_bytes(*len) as usize);
            let (_, kind, seq, payload) = split_body(body);
            let record = Record::decode(kind, payload)
                .map_err(|detail| SpoolError::MalformedRecord { seq, detail })?;
            records.push(SpooledRecord { seq, record });
            rest = next;
        }
        Ok(records)
    }

    /// Acknowledges every record up to `seq`, and removes them from the file.
    ///
    /// Acknowledging a seq at or before [`acknowledged`](Spool::acknowledged) does nothing.
    /// The new acknowledged seq is durable when this returns.
    pub fn acknowledge(&mut self, seq: Seq) -> Result<(), SpoolError> {
        let last = self.last_seq();
        if seq > last {
            return Err(SpoolError::AckAhead { seq, last });
        }
        if seq <= self.acknowledged {
            return Ok(());
        }
        let removed = usize::try_from(seq - self.acknowledged).expect("an index");
        let tail_start = self.offsets.get(removed).copied().unwrap_or(self.end);
        let tail_len = self.end - tail_start;
        self.file.seek(SeekFrom::Start(tail_start))?;
        let old = &mut self.file;
        let (tmp, file) = write_replacement(&self.path, seq, |out| {
            let copied = io::copy(&mut old.take(tail_len), out)?;
            if copied == tail_len {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the spool shrank while it was compacted",
                ))
            }
        })?;
        fs::rename(&tmp, &self.path)?;
        // The new file is the spool from here on, whatever happens next.
        self.file = file;
        self.offsets = self.offsets[removed..]
            .iter()
            .map(|offset| offset - tail_start + HEADER_LEN)
            .collect();
        self.end = HEADER_LEN + tail_len;
        self.acknowledged = seq;
        sync_parent(&self.path)?;
        Ok(())
    }
}

/// Splits a record's body, everything after its length, into its CRC, kind, seq and
/// payload. The body must be at least [`RECORD_FIXED_LEN`] bytes.
fn split_body(body: &[u8]) -> (u32, u8, Seq, &[u8]) {
    let (crc, rest) = body.split_at(CRC_LEN);
    let (&kind, rest) = rest.split_first().expect("a kind byte");
    let (seq, payload) = rest.split_at(8);
    (
        u32::from_be_bytes(crc.try_into().expect("4 bytes")),
        kind,
        u64::from_be_bytes(seq.try_into().expect("8 bytes")),
        payload,
    )
}

/// Writes a spool header with `acknowledged`, then whatever `write_rest` writes, to the
/// spool's temporary file `<name>.tmp`, and syncs it. Returns the temporary file's path
/// and the file, open and locked, for the caller to move into place.
fn write_replacement(
    path: &Path,
    acknowledged: Seq,
    write_rest: impl FnOnce(&mut File) -> io::Result<()>,
) -> Result<(PathBuf, File), SpoolError> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    let mut out = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&tmp)?;
    // Lock before truncating, so a leftover file another live spool is using stays whole.
    lock(&out)?;
    out.set_len(0)?;
    out.write_all(&MAGIC)?;
    out.write_all(&SPOOL_FORMAT_VERSION.to_be_bytes())?;
    out.write_all(&acknowledged.to_be_bytes())?;
    write_rest(&mut out)?;
    out.sync_all()?;
    Ok((tmp, out))
}

/// Takes the spool's exclusive lock on `file`, or fails with [`SpoolError::Locked`].
fn lock(file: &File) -> Result<(), SpoolError> {
    file.try_lock().map_err(|err| match err {
        TryLockError::WouldBlock => SpoolError::Locked,
        TryLockError::Error(err) => SpoolError::Io(err),
    })
}

/// Syncs the directory holding `path`, so a rename or link into it survives a power loss.
fn sync_parent(path: &Path) -> io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    File::open(dir)?.sync_all()
}

/// Fills `buf`, or returns `false` if the reader ends first.
fn read_full(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    match reader.read_exact(buf) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(err),
    }
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// CRC-32 (IEEE 802.3), as zlib and PNG compute it.
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, &byte| {
        CRC_TABLE[usize::from((crc as u8) ^ byte)] ^ (crc >> 8)
    })
}
