//! A server session over a small in-memory Steady core, for what the conformance fixtures can't
//! reach.
#![allow(dead_code, reason = "each test binary uses only part of it")]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use serde_json::json;
use stead_protocol::codec::Frame;
use stead_protocol::handshake::{Auth, Build, Capabilities, ClientKind, Hello, PROTOCOL_MAJOR};
use stead_protocol::pairing::PairingCode;
use stead_protocol::request::{Outcome, Request, RequestBody, RequestError};
use stead_protocol::server::{
    BuildMismatchDecision, BuildMismatchPolicy, DEFAULT_SNAPSHOT_CHUNK_BYTES, DedupeKey,
    DedupeStore, DeviceRegistry, EnvironmentIndexHead, EnvironmentIndexSnapshot,
    EnvironmentIndexSource, Listener, NewDevice, Output, PairingCodeStore, Principal,
    RecordedIndexChange, RecordedResponse, RegisteredDevice, RequestHandler, ServerConfig,
    ServerSession, StoredPairingCode, TerminalSnapshot, TerminalSource, TerminalViewId,
    ThreadLogHead, ThreadLogSnapshot, ThreadLogSource,
};
use stead_protocol::stream::{Cursor, Epoch, Stream};
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::{Entry, Items, ThreadId, fold};
use stead_protocol::{ControlFrame, Nonce, Timestamp, Ulid, UuidV7};

/// Steady core with Thread logs and one blank Terminal, which records what it is asked for.
#[derive(Clone, Default)]
pub struct Steady {
    pub logs: Rc<RefCell<HashMap<ThreadId, Vec<Entry>>>>,
    /// How many times a Thread's log was read.
    pub log_reads: Rc<Cell<usize>>,
    /// How many entries those reads gave, over all.
    pub entries_read: Rc<Cell<usize>>,
    pub attached: Rc<RefCell<Vec<TerminalViewId>>>,
    pub detached: Rc<RefCell<Vec<TerminalViewId>>>,
    /// Each View it was asked to resync, with the id it goes by after.
    pub resynced: Rc<RefCell<Vec<(TerminalViewId, TerminalViewId)>>>,
    /// The snapshot it resyncs a View with, or `None` once the Terminal is gone.
    pub resync: Rc<RefCell<Option<TerminalSnapshot>>>,
    /// The ids of the requests it has begun, which the test answers.
    pub begun: Rc<RefCell<Vec<u64>>>,
    /// Paired Devices registered with this Steady.
    pub devices: Rc<RefCell<HashMap<Ulid, RegisteredDevice>>>,
    /// The pairing codes it has minted.
    pub pairing_codes: Rc<RefCell<HashMap<PairingCode, StoredPairingCode>>>,
    /// The ids it gives the next Devices that pair. Without one, it finds each code used.
    pub next_device_ids: Rc<RefCell<VecDeque<Ulid>>>,
    /// The Devices that have paired with it.
    pub paired: Rc<RefCell<Vec<NewDevice>>>,
    /// Dedupe lookups observed by this Steady, recording `(principal, client_request_id)`.
    pub dedupe_lookups: Rc<RefCell<Vec<(Principal, UuidV7)>>>,
    /// `(device_id, now)` observations from [`DeviceRegistry::device_seen`].
    pub devices_seen: Rc<RefCell<Vec<(Ulid, Timestamp)>>>,
}

impl TerminalSource for Steady {
    fn attach_terminal(
        &mut self,
        view: TerminalViewId,
        _: &TerminalId,
        size: TerminalSize,
    ) -> Result<TerminalSnapshot, RequestError> {
        self.attached.borrow_mut().push(view);
        Ok(blank(size))
    }

    fn resize_terminal_view(&mut self, _: TerminalViewId, _: &TerminalId, _: TerminalSize) {}

    fn terminal_input(&mut self, _: TerminalViewId, _: &TerminalId, _: Vec<u8>) {}

    fn resync_terminal_view(
        &mut self,
        view: TerminalViewId,
        renewed: TerminalViewId,
        _: &TerminalId,
    ) -> Option<TerminalSnapshot> {
        self.resynced.borrow_mut().push((view, renewed));
        self.resync.borrow().clone()
    }

    fn detach_terminal(&mut self, view: TerminalViewId, _: &TerminalId) {
        self.detached.borrow_mut().push(view);
    }
}

impl BuildMismatchPolicy for Steady {
    fn local_build_mismatch(&mut self, _: &Build) -> BuildMismatchDecision {
        BuildMismatchDecision::Refuse
    }
}

impl DeviceRegistry for Steady {
    fn device(&mut self, device_id: Ulid) -> Option<RegisteredDevice> {
        self.devices.borrow().get(&device_id).copied()
    }

    fn device_seen(&mut self, device_id: Ulid, now: Timestamp) {
        self.devices_seen.borrow_mut().push((device_id, now));
    }
}

impl PairingCodeStore for Steady {
    fn pairing_code(&mut self, code: &PairingCode) -> Option<StoredPairingCode> {
        self.pairing_codes.borrow().get(code).copied()
    }

    fn record_wrong_pairing_attempt(&mut self, code: &PairingCode) {
        if let Some(stored) = self.pairing_codes.borrow_mut().get_mut(code) {
            stored.wrong_attempts += 1;
        }
    }

    fn pair_device(&mut self, code: &PairingCode, device: NewDevice, _: Timestamp) -> Option<Ulid> {
        let device_id = self.next_device_ids.borrow_mut().pop_front()?;
        self.pairing_codes.borrow_mut().get_mut(code)?.used = true;
        let registered = RegisteredDevice {
            public_key: device.public_key,
            revoked: false,
        };
        self.devices.borrow_mut().insert(device_id, registered);
        self.paired.borrow_mut().push(device);
        Some(device_id)
    }
}

impl DedupeStore for Steady {
    fn recorded_response(&mut self, key: &DedupeKey) -> Option<RecordedResponse> {
        self.dedupe_lookups
            .borrow_mut()
            .push((key.principal, key.client_request_id));
        None
    }
}

impl RequestHandler for Steady {
    fn begin_request(
        &mut self,
        id: u64,
        _: RequestBody,
        _: Option<DedupeKey>,
        _: Timestamp,
    ) -> Option<RequestBody> {
        self.begun.borrow_mut().push(id);
        None
    }

    fn handle_request(
        &mut self,
        _: Principal,
        body: RequestBody,
        _: Option<DedupeKey>,
        _: Timestamp,
    ) -> Outcome {
        panic!("the session answers every request here itself, not {body:?}");
    }
}

impl Steady {
    /// Adds messages to the log of `thread_id` until it has `len` entries, with one item each.
    pub fn grow_log(&self, thread_id: &ThreadId, len: u64) {
        let mut logs = self.logs.borrow_mut();
        let log = logs.entry(thread_id.clone()).or_default();
        log.extend((log.len() as u64 + 1..=len).map(|seq| {
            let entry = json!({ "seq": seq, "timestamp": "2026-12-18T09:30:00.000Z",
            "body": { "type": "create", "item": {
                "id": format!("01KCRT0000ITEM{seq:012}"), "session_index": 0, "origin": "live",
                "type": "assistant_message", "text": "Hello",
            }}});
            serde_json::from_value(entry).unwrap()
        }));
    }

    fn read_log<T>(&self, thread_id: &ThreadId, read: impl FnOnce(&[Entry]) -> T) -> Option<T> {
        self.log_reads.set(self.log_reads.get() + 1);
        self.logs.borrow().get(thread_id).map(|log| read(log))
    }
}

fn cursor(log: &[Entry]) -> Cursor {
    Cursor {
        epoch: Epoch("01KCRT0000EP0CH00000000001".parse().unwrap()),
        seq: log.len() as u64,
    }
}

impl ThreadLogSource for Steady {
    fn thread_log_head(&mut self, thread_id: &ThreadId) -> Option<ThreadLogHead> {
        self.read_log(thread_id, |log| ThreadLogHead {
            cursor: cursor(log),
            retained_from_seq: 1,
        })
    }

    fn thread_log_entries_after(
        &mut self,
        thread_id: &ThreadId,
        cursor: &Cursor,
        limit: usize,
    ) -> Option<Vec<Entry>> {
        let entries: Vec<Entry> = self.read_log(thread_id, |log| {
            let after = log.iter().skip(cursor.seq as usize);
            after.take(limit).cloned().collect()
        })?;
        self.entries_read
            .set(self.entries_read.get() + entries.len());
        Some(entries)
    }

    fn thread_log_snapshot(&mut self, thread_id: &ThreadId) -> Option<ThreadLogSnapshot> {
        self.read_log(thread_id, |log| ThreadLogSnapshot {
            cursor: cursor(log),
            items: log.iter().fold(Items::new(), fold),
        })
    }

    fn thread_log_items_at(&mut self, thread_id: &ThreadId, cursor: &Cursor) -> Option<Items> {
        self.read_log(thread_id, |log| {
            let sent = log.iter().take(cursor.seq as usize);
            sent.fold(Items::new(), fold)
        })
    }
}

impl EnvironmentIndexSource for Steady {
    fn environment_index_head(&mut self) -> Option<EnvironmentIndexHead> {
        None
    }

    fn environment_index_changes_after(
        &mut self,
        _: &Cursor,
        _: usize,
    ) -> Option<Vec<RecordedIndexChange>> {
        None
    }

    fn environment_index_snapshot(&mut self) -> Option<EnvironmentIndexSnapshot> {
        None
    }
}

pub fn blank(size: TerminalSize) -> TerminalSnapshot {
    TerminalSnapshot {
        size,
        bytes: Vec::new(),
    }
}

pub fn send(session: &mut ServerSession<Steady>, frame: ControlFrame) {
    let now = Timestamp::from_unix_millis(0).unwrap();
    session.handle_frame(Frame::Control(frame), now);
}

pub fn request(session: &mut ServerSession<Steady>, id: u64, body: RequestBody) {
    send(
        session,
        ControlFrame::Request(Request {
            id,
            client_request_id: None,
            body,
        }),
    );
}

const SIZE: (u16, u16) = (80, 24);

/// Attaches a View to the Terminal under subscription id 1.
pub fn attach(session: &mut ServerSession<Steady>, id: u64) {
    let body = RequestBody::Subscribe {
        subscription_id: 1,
        stream: Stream::Terminal {
            terminal_id: TerminalId::new("01KCRT0000TERM000000000001"),
            size: TerminalSize::new(SIZE.0, SIZE.1).unwrap(),
        },
    };
    request(session, id, body);
}

pub fn drain(session: &mut ServerSession<Steady>) -> Vec<Output> {
    std::iter::from_fn(|| session.poll_output()).collect()
}

/// A session past the handshake, whose queue takes `outbound_queue_bytes`.
pub fn open_session(steady: Steady, outbound_queue_bytes: usize) -> ServerSession<Steady> {
    open_session_with_chunks(steady, DEFAULT_SNAPSHOT_CHUNK_BYTES, outbound_queue_bytes)
}

/// A session past the handshake, with explicit chunk and outbound queue budgets.
pub fn open_session_with_chunks(
    steady: Steady,
    snapshot_chunk_bytes: usize,
    outbound_queue_bytes: usize,
) -> ServerSession<Steady> {
    let build = Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    };
    let config = ServerConfig {
        environment_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
        build: build.clone(),
        capabilities: Capabilities::new(),
        listener: Listener::Local,
        snapshot_chunk_bytes,
        outbound_queue_bytes,
    };
    let mut session = ServerSession::new(config, Nonce::from_bytes([0; Nonce::LEN]), steady);
    let hello = Hello {
        protocol_major: PROTOCOL_MAJOR,
        build,
        capabilities: Capabilities::new(),
        client_kind: ClientKind::Stead,
        auth: Auth::Local,
    };
    send(&mut session, ControlFrame::Hello(hello));
    assert!(session.is_open());
    // What the handshake sent is out of the way.
    drain(&mut session);
    session
}
