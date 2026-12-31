//! Plays a script against the server session, with in-memory storage traits and hooks.

use std::cell::{RefCell, RefMut};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::rc::Rc;

use serde_json::Value;
use stead_protocol::Timestamp;
use stead_protocol::codec::Frame;
use stead_protocol::environment_index::{IndexChange, IndexRecords};
use stead_protocol::handshake::Build;
use stead_protocol::pairing::{PairingCode, PairingCodeRef};
use stead_protocol::request::{
    DEDUPE_WINDOW, ErrorCode, Outcome, RequestBody, RequestError, ResponseBody,
};
use stead_protocol::server::{
    BuildMismatchDecision, BuildMismatchPolicy, DEFAULT_OUTBOUND_QUEUE_BYTES,
    DEFAULT_SNAPSHOT_CHUNK_BYTES, DedupeKey, DedupeStore, DeviceRegistry, EnvironmentIndexHead,
    EnvironmentIndexSnapshot, EnvironmentIndexSource, Listener, NewDevice, Output,
    PairingCodeStore, Principal, RecordedIndexChange, RecordedResponse, RegisteredDevice,
    RequestHandler, ServerConfig, ServerSession, StoredPairingCode, TerminalSnapshot,
    TerminalSource, TerminalViewId, ThreadLogHead, ThreadLogSnapshot, ThreadLogSource,
};
use stead_protocol::stream::{Cursor, Epoch};
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::{Entry, Items, ThreadId, fold};
use stead_protocol::{Nonce, Ulid};

use crate::script::{
    Action, Hex, ListenerSetup, PairingCodeSetup, PolicyAnswer, Script, Step, TerminalSetup,
    ThreadLogSetup,
};

/// Steady core in memory: the hooks, answering as the script's setup says, and the
/// storage, which outlives each connection.
struct InMemorySteady {
    answer: PolicyAnswer,
    storage: Rc<RefCell<Storage>>,
}

#[derive(Default)]
struct Storage {
    count: u64,
    devices: HashMap<Ulid, RegisteredDevice>,
    pairing_codes: Vec<PairingCodeSetup>,
    next_device_ids: VecDeque<Ulid>,
    /// The Devices whose revocation the session hasn't been told of.
    revocations: Vec<Ulid>,
    dedupe: HashMap<DedupeKey, RecordedResponse>,
    thread_logs: HashMap<ThreadId, ThreadLogSetup>,
    environment_index: Option<EnvironmentIndex>,
    outcomes: VecDeque<Outcome>,
    /// The slow requests it has begun, with their outcomes, which it gives once the session has
    /// nothing else to send.
    begun: VecDeque<(u64, Outcome)>,
    terminals: HashMap<TerminalId, Terminal>,
    /// What the Terminals have done that the session hasn't been told of, in order.
    terminal_events: VecDeque<(TerminalViewId, TerminalEvent)>,
}

/// A Terminal whose program echoes its input.
struct Terminal {
    size: TerminalSize,
    /// Every byte it has shown.
    shown: Vec<u8>,
    /// The size of each View attached to it.
    views: BTreeMap<TerminalViewId, TerminalSize>,
}

/// What Steady core tells the session of one View's Terminal.
#[derive(Clone)]
enum TerminalEvent {
    Output(Vec<u8>),
    Resync(TerminalSnapshot),
}

impl Terminal {
    fn new(setup: &TerminalSetup) -> Self {
        Self {
            size: setup.size,
            shown: setup.screen.0.clone(),
            views: BTreeMap::new(),
        }
    }

    fn snapshot(&self) -> TerminalSnapshot {
        TerminalSnapshot {
            size: self.size,
            bytes: [
                format!("\x1b[8;{};{}t", self.size.rows, self.size.columns).as_bytes(),
                &self.shown,
            ]
            .concat(),
        }
    }
}

impl PairingCodeSetup {
    fn stored(&self) -> StoredPairingCode {
        StoredPairingCode {
            expires_at: self.expires_at,
            wrong_attempts: self.wrong_attempts,
            used: self.used,
        }
    }
}

impl Storage {
    fn pairing_code(&mut self, code: &PairingCode) -> Option<&mut PairingCodeSetup> {
        self.pairing_codes.iter_mut().find(|it| it.code == *code)
    }

    /// Revokes the Device and the pairing codes it minted.
    fn revoke_device(&mut self, device_id: Ulid) -> Outcome {
        let Some(device) = self.devices.get_mut(&device_id) else {
            return Outcome::Error(RequestError::new(
                ErrorCode::UnknownDevice,
                "there is no such Device",
            ));
        };
        device.revoked = true;
        self.pairing_codes
            .retain(|code| code.minted_by != Some(device_id));
        self.revocations.push(device_id);
        Outcome::Result(ResponseBody::DeviceRevoked)
    }

    fn revoke_pairing_code(&mut self, code: &PairingCodeRef, now: Timestamp) -> Outcome {
        let named = |it: &PairingCodeSetup| match code {
            PairingCodeRef::Id { id } => it.id == *id,
            PairingCodeRef::Code { code } => it.code == *code,
        };
        let at = self
            .pairing_codes
            .iter()
            .position(|it| named(it) && it.stored().is_outstanding(now));
        let Some(at) = at else {
            return Outcome::Error(RequestError::new(
                ErrorCode::UnknownPairingCode,
                "no such pairing code is outstanding",
            ));
        };
        self.pairing_codes.remove(at);
        Outcome::Result(ResponseBody::PairCodeRevoked)
    }

    fn terminal(&mut self, terminal_id: &TerminalId) -> &mut Terminal {
        self.terminals
            .get_mut(terminal_id)
            .unwrap_or_else(|| panic!("there is no Terminal {terminal_id}"))
    }

    /// The program in the Terminal shows `bytes`, which reach every View.
    fn show(&mut self, terminal_id: &TerminalId, bytes: &[u8]) {
        let terminal = self.terminal(terminal_id);
        terminal.shown.extend_from_slice(bytes);
        let output = TerminalEvent::Output(bytes.to_vec());
        self.tell_views(terminal_id, &output);
    }

    /// The Terminal takes `size`. If that changes it, every View starts over.
    fn resize(&mut self, terminal_id: &TerminalId, size: TerminalSize) {
        let terminal = self.terminal(terminal_id);
        if terminal.size == size {
            return;
        }
        terminal.size = size;
        let resync = TerminalEvent::Resync(terminal.snapshot());
        self.tell_views(terminal_id, &resync);
    }

    fn tell_views(&mut self, terminal_id: &TerminalId, event: &TerminalEvent) {
        let views = self.terminals[terminal_id].views.keys();
        self.terminal_events
            .extend(views.map(|&view| (view, event.clone())));
    }
}

struct EnvironmentIndex {
    epoch: Epoch,
    records: IndexRecords,
    head: u64,
    /// The changes not pruned yet.
    changes: Vec<RecordedIndexChange>,
}

impl EnvironmentIndex {
    fn new(epoch: Epoch, changes: &[IndexChange], now: Timestamp) -> Self {
        let mut index = Self {
            epoch,
            records: IndexRecords::new(),
            head: 0,
            changes: Vec::new(),
        };
        index.change(changes, now);
        index
    }

    fn change(&mut self, changes: &[IndexChange], now: Timestamp) {
        for change in changes {
            self.head += 1;
            self.records.apply(change.clone());
            self.changes.push(RecordedIndexChange {
                seq: self.head,
                recorded_at: now,
                change: change.clone(),
            });
        }
    }

    fn cursor(&self) -> Cursor {
        Cursor {
            epoch: self.epoch,
            seq: self.head,
        }
    }

    fn retained_from_seq(&self) -> u64 {
        self.changes
            .first()
            .map_or(self.head + 1, |change| change.seq)
    }
}

impl ThreadLogSetup {
    fn head(&self) -> Cursor {
        let seq = self
            .entries
            .last()
            .map_or(self.retained_from_seq - 1, |entry| entry.seq);
        Cursor {
            epoch: self.epoch,
            seq,
        }
    }

    /// The fold of every entry up to `seq`.
    fn items_at(&self, seq: u64) -> Items {
        let entries = self.entries.iter().filter(|entry| entry.seq <= seq);
        entries.fold(Items::new(), fold)
    }
}

impl ThreadLogSource for InMemorySteady {
    fn thread_log_head(&mut self, thread_id: &ThreadId) -> Option<ThreadLogHead> {
        let storage = self.storage.borrow();
        let log = storage.thread_logs.get(thread_id)?;
        Some(ThreadLogHead {
            cursor: log.head(),
            retained_from_seq: log.retained_from_seq,
        })
    }

    fn thread_log_entries_after(
        &mut self,
        thread_id: &ThreadId,
        cursor: &Cursor,
        limit: usize,
    ) -> Option<Vec<Entry>> {
        let storage = self.storage.borrow();
        let log = storage
            .thread_logs
            .get(thread_id)
            .filter(|log| log.epoch == cursor.epoch)?;
        let after = log.entries.iter().filter(|entry| entry.seq > cursor.seq);
        Some(after.take(limit).cloned().collect())
    }

    fn thread_log_snapshot(&mut self, thread_id: &ThreadId) -> Option<ThreadLogSnapshot> {
        let storage = self.storage.borrow();
        let log = storage.thread_logs.get(thread_id)?;
        let mut cursor = log.head();
        cursor.seq = log.snapshot_seq.unwrap_or(cursor.seq);
        let items = log.items_at(cursor.seq);
        Some(ThreadLogSnapshot { cursor, items })
    }

    fn thread_log_items_at(&mut self, thread_id: &ThreadId, cursor: &Cursor) -> Option<Items> {
        let storage = self.storage.borrow();
        let log = storage
            .thread_logs
            .get(thread_id)
            .filter(|log| log.epoch == cursor.epoch)?;
        Some(log.items_at(cursor.seq))
    }
}

impl EnvironmentIndexSource for InMemorySteady {
    fn environment_index_head(&mut self) -> Option<EnvironmentIndexHead> {
        let storage = self.storage.borrow();
        let index = storage.environment_index.as_ref()?;
        Some(EnvironmentIndexHead {
            cursor: index.cursor(),
            retained_from_seq: index.retained_from_seq(),
        })
    }

    fn environment_index_changes_after(
        &mut self,
        cursor: &Cursor,
        limit: usize,
    ) -> Option<Vec<RecordedIndexChange>> {
        let storage = self.storage.borrow();
        let index = storage.environment_index.as_ref().filter(|index| {
            index.epoch == cursor.epoch && cursor.seq + 1 >= index.retained_from_seq()
        })?;
        let after = index.changes.iter().filter(|it| it.seq > cursor.seq);
        Some(after.take(limit).cloned().collect())
    }

    fn environment_index_snapshot(&mut self) -> Option<EnvironmentIndexSnapshot> {
        let storage = self.storage.borrow();
        let index = storage.environment_index.as_ref()?;
        Some(EnvironmentIndexSnapshot {
            cursor: index.cursor(),
            records: index.records.clone(),
        })
    }
}

impl TerminalSource for InMemorySteady {
    fn attach_terminal(
        &mut self,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        size: TerminalSize,
    ) -> Result<TerminalSnapshot, RequestError> {
        let mut storage = self.storage.borrow_mut();
        if !storage.terminals.contains_key(terminal_id) {
            return Err(RequestError::new(
                ErrorCode::UnknownTerminal,
                "there is no such Terminal",
            ));
        }
        storage.resize(terminal_id, size);
        let terminal = storage.terminal(terminal_id);
        terminal.views.insert(view, size);
        Ok(terminal.snapshot())
    }

    fn resize_terminal_view(
        &mut self,
        view: TerminalViewId,
        terminal_id: &TerminalId,
        size: TerminalSize,
    ) {
        let mut storage = self.storage.borrow_mut();
        storage.terminal(terminal_id).views.insert(view, size);
        storage.resize(terminal_id, size);
    }

    fn terminal_input(&mut self, view: TerminalViewId, terminal_id: &TerminalId, bytes: Vec<u8>) {
        let mut storage = self.storage.borrow_mut();
        let size = storage.terminal(terminal_id).views[&view];
        storage.resize(terminal_id, size);
        storage.show(terminal_id, &bytes);
    }

    fn resync_terminal_view(
        &mut self,
        view: TerminalViewId,
        renewed: TerminalViewId,
        terminal_id: &TerminalId,
    ) -> Option<TerminalSnapshot> {
        let mut storage = self.storage.borrow_mut();
        let terminal = storage.terminal(terminal_id);
        let size = terminal.views.remove(&view)?;
        terminal.views.insert(renewed, size);
        Some(terminal.snapshot())
    }

    fn detach_terminal(&mut self, view: TerminalViewId, terminal_id: &TerminalId) {
        let mut storage = self.storage.borrow_mut();
        storage.terminal(terminal_id).views.remove(&view);
    }
}

impl BuildMismatchPolicy for InMemorySteady {
    fn local_build_mismatch(&mut self, _client_build: &Build) -> BuildMismatchDecision {
        match self.answer {
            PolicyAnswer::Refuse => BuildMismatchDecision::Refuse,
            PolicyAnswer::ReExec => BuildMismatchDecision::ReExec,
        }
    }
}

impl DeviceRegistry for InMemorySteady {
    fn device(&mut self, device_id: Ulid) -> Option<RegisteredDevice> {
        self.storage.borrow().devices.get(&device_id).copied()
    }
}

impl PairingCodeStore for InMemorySteady {
    fn pairing_code(&mut self, code: &PairingCode) -> Option<StoredPairingCode> {
        let mut storage = self.storage.borrow_mut();
        storage.pairing_code(code).map(|it| it.stored())
    }

    fn record_wrong_pairing_attempt(&mut self, code: &PairingCode) {
        if let Some(code) = self.storage.borrow_mut().pairing_code(code) {
            code.wrong_attempts += 1;
        }
    }

    fn pair_device(
        &mut self,
        code: &PairingCode,
        device: NewDevice,
        now: Timestamp,
    ) -> Option<Ulid> {
        let mut storage = self.storage.borrow_mut();
        storage
            .pairing_code(code)
            .filter(|it| it.stored().is_outstanding(now))?
            .used = true;
        let device_id = storage
            .next_device_ids
            .pop_front()
            .expect("the setup has an id for every Device that pairs");
        let registered = RegisteredDevice {
            public_key: device.public_key,
            revoked: false,
        };
        storage.devices.insert(device_id, registered);
        Some(device_id)
    }
}

impl DedupeStore for InMemorySteady {
    fn recorded_response(&mut self, key: &DedupeKey) -> Option<RecordedResponse> {
        self.storage.borrow().dedupe.get(key).cloned()
    }
}

impl RequestHandler for InMemorySteady {
    fn begin_request(
        &mut self,
        id: u64,
        body: RequestBody,
        key: Option<DedupeKey>,
        now: Timestamp,
    ) -> Option<RequestBody> {
        if !matches!(
            body,
            RequestBody::ProjectClone { .. }
                | RequestBody::HarnessList
                | RequestBody::ModelList { .. }
        ) {
            return Some(body);
        }
        let principal = key.map_or(Principal::Local, |key| key.principal);
        let outcome = self.handle_request(principal, body, key, now);
        self.storage.borrow_mut().begun.push_back((id, outcome));
        None
    }

    fn handle_request(
        &mut self,
        _principal: Principal,
        body: RequestBody,
        dedupe_key: Option<DedupeKey>,
        now: Timestamp,
    ) -> Outcome {
        let mut storage = self.storage.borrow_mut();
        // Steady core must look the key up again inside its transaction; one connection at
        // a time can't race, but the in-memory handler keeps the contract anyway.
        if let Some(recorded) = dedupe_key.and_then(|key| storage.dedupe.get(&key)) {
            let age = i128::from(now.unix_millis() - recorded.recorded_at.unix_millis());
            if age < DEDUPE_WINDOW.as_millis() as i128 {
                return recorded.outcome.clone();
            }
        }
        let outcome = match body {
            RequestBody::TestIncrement => {
                storage.count += 1;
                Outcome::Result(ResponseBody::TestIncremented {
                    count: storage.count,
                })
            }
            RequestBody::DeviceRevoke { device_id } => storage.revoke_device(device_id),
            RequestBody::PairCodeRevoke { pairing_code } => {
                storage.revoke_pairing_code(&pairing_code, now)
            }
            other => storage
                .outcomes
                .pop_front()
                .unwrap_or_else(|| panic!("the setup has no outcome for {other:?}")),
        };
        if let Some(key) = dedupe_key {
            let recorded = RecordedResponse {
                recorded_at: now,
                outcome: outcome.clone(),
            };
            storage.dedupe.insert(key, recorded);
        }
        outcome
    }
}

/// What the server session did, in a form a script step can be compared with.
#[derive(Debug, PartialEq)]
enum Observed {
    Sent(Value),
    SentStream(u32, Hex),
    Closed,
}

fn observe(output: Output) -> Observed {
    match output {
        Output::Send(Frame::Control(frame)) => Observed::Sent(serde_json::to_value(frame).unwrap()),
        Output::Send(Frame::Stream { stream_id, bytes }) => {
            Observed::SentStream(stream_id, Hex(bytes))
        }
        Output::Close => Observed::Closed,
    }
}

/// The frame a `client` or `client_stream` step sends.
fn client_frame(step: &Step, line: usize) -> Result<Frame, String> {
    match step {
        Step::Client { frame } => serde_json::from_value(frame.clone())
            .map(Frame::Control)
            .map_err(|err| format!("line {line}: not a control frame: {err}")),
        Step::ClientStream { stream_id, bytes } => Ok(Frame::Stream {
            stream_id: *stream_id,
            bytes: bytes.0.clone(),
        }),
        _ => Err(format!("line {line}: the client sends nothing here")),
    }
}

/// Changes the stored log of `thread_id`, then tells the session, as Steady core would after
/// committing the change.
fn change_thread_log(
    storage: &RefCell<Storage>,
    session: &mut ServerSession<InMemorySteady>,
    thread_id: &ThreadId,
    line: usize,
    change: impl FnOnce(&mut ThreadLogSetup),
) -> Result<(), String> {
    let mut stored = storage.borrow_mut();
    let log = stored
        .thread_logs
        .get_mut(thread_id)
        .ok_or(format!("line {line}: there is no Thread log {thread_id}"))?;
    change(log);
    drop(stored);
    session.thread_log_changed(thread_id);
    Ok(())
}

/// The stored Environment index, for a step that changes it.
fn stored_index(
    storage: &RefCell<Storage>,
    line: usize,
) -> Result<RefMut<'_, EnvironmentIndex>, String> {
    RefMut::filter_map(storage.borrow_mut(), |it| it.environment_index.as_mut())
        .map_err(|_| format!("line {line}: there is no Environment index"))
}

/// Tells the session what its Views' Terminals have done, as Steady core would as it happens.
fn deliver_terminal_events(
    storage: &RefCell<Storage>,
    session: &mut ServerSession<InMemorySteady>,
) {
    let events = std::mem::take(&mut storage.borrow_mut().terminal_events);
    for (view, event) in events {
        match event {
            TerminalEvent::Output(bytes) => session.terminal_output(view, &bytes),
            TerminalEvent::Resync(snapshot) => session.terminal_resync(view, &snapshot),
        }
    }
}

/// Tells the session of the Devices that have been revoked, as Steady core would after committing.
fn deliver_revocations(storage: &RefCell<Storage>, session: &mut ServerSession<InMemorySteady>) {
    let revocations = std::mem::take(&mut storage.borrow_mut().revocations);
    for device_id in revocations {
        session.device_revoked(device_id);
    }
}

/// Plays `script` against a fresh server session, or says where it diverged.
pub fn run(script: &Script) -> Result<(), String> {
    let setup = &script.setup.server;
    let config = ServerConfig {
        environment_id: setup.environment_id,
        build: setup.build.clone(),
        capabilities: setup.capabilities.clone(),
        listener: match setup.listener {
            ListenerSetup::Local => Listener::Local,
            ListenerSetup::Ws => Listener::WebSocket,
        },
        snapshot_chunk_bytes: setup
            .snapshot_chunk_bytes
            .unwrap_or(DEFAULT_SNAPSHOT_CHUNK_BYTES),
        outbound_queue_bytes: setup
            .outbound_queue_bytes
            .unwrap_or(DEFAULT_OUTBOUND_QUEUE_BYTES),
    };
    let storage = Rc::new(RefCell::new(Storage {
        devices: script
            .setup
            .devices
            .iter()
            .map(|device| {
                (
                    device.device_id,
                    RegisteredDevice {
                        public_key: device.public_key,
                        revoked: device.revoked,
                    },
                )
            })
            .collect(),
        pairing_codes: script.setup.pairing_codes.clone(),
        next_device_ids: script.setup.next_device_ids.iter().copied().collect(),
        thread_logs: script
            .setup
            .thread_logs
            .iter()
            .map(|log| (log.thread_id.clone(), log.clone()))
            .collect(),
        environment_index: script
            .setup
            .environment_index
            .as_ref()
            .map(|index| EnvironmentIndex::new(index.epoch, &index.changes, script.setup.now)),
        outcomes: script.setup.outcomes.iter().cloned().collect(),
        terminals: script
            .setup
            .terminals
            .iter()
            .map(|terminal| (terminal.terminal_id.clone(), Terminal::new(terminal)))
            .collect(),
        ..Storage::default()
    }));
    let mut nonces: VecDeque<Nonce> = std::iter::once(setup.nonce)
        .chain(setup.next_nonces.iter().copied())
        .collect();
    let mut connect = || {
        // The Views and the slow requests of the connection before are gone with it.
        for terminal in storage.borrow_mut().terminals.values_mut() {
            terminal.views.clear();
        }
        storage.borrow_mut().begun.clear();
        let nonce = nonces.pop_front().unwrap_or(setup.nonce);
        let steady = InMemorySteady {
            answer: script.setup.build_mismatch_policy,
            storage: Rc::clone(&storage),
        };
        ServerSession::new(config.clone(), nonce, steady)
    };
    let mut session = connect();
    let mut now = script.setup.now;
    let mut client_reads = true;
    let mut closed = false;

    for (index, step) in script.steps.iter().enumerate() {
        // Line 1 is the setup.
        let line = index + 2;
        let expected = match step {
            Step::Server { frame } => {
                client_reads = true;
                if std::mem::take(&mut closed) {
                    session = connect();
                }
                Observed::Sent(frame.clone())
            }
            Step::ServerStream { stream_id, bytes } => {
                client_reads = true;
                Observed::SentStream(*stream_id, bytes.clone())
            }
            Step::ServerCloses => Observed::Closed,
            Step::Client { .. } | Step::ClientStream { .. } => {
                if client_reads && let Some(output) = session.poll_output() {
                    return Err(format!(
                        "line {line}: the server did {:?} before the client's frame",
                        observe(output)
                    ));
                }
                session.handle_frame(client_frame(step, line)?, now);
                deliver_terminal_events(&storage, &mut session);
                deliver_revocations(&storage, &mut session);
                continue;
            }
            Step::ClientStopsReading => {
                client_reads = false;
                continue;
            }
            Step::TerminalOutput { terminal_id, bytes } => {
                storage.borrow_mut().show(terminal_id, &bytes.0);
                deliver_terminal_events(&storage, &mut session);
                continue;
            }
            Step::OtherViewResizes { terminal_id, size } => {
                storage.borrow_mut().resize(terminal_id, *size);
                deliver_terminal_events(&storage, &mut session);
                continue;
            }
            Step::NotificationClicked { click } => {
                session.notification_clicked(click.clone());
                continue;
            }
            Step::OtherClientRevokesDevice { device_id } => {
                let outcome = storage.borrow_mut().revoke_device(*device_id);
                if let Outcome::Error(error) = outcome {
                    return Err(format!("line {line}: {}", error.message));
                }
                deliver_revocations(&storage, &mut session);
                continue;
            }
            Step::ServerCloseWithReason { reason } => {
                session.close_with_reason(*reason);
                continue;
            }
            Step::Append { thread_id, entries } => {
                change_thread_log(&storage, &mut session, thread_id, line, |log| {
                    log.entries.extend(entries.iter().cloned());
                })?;
                continue;
            }
            Step::ReplaceThreadLog {
                thread_id,
                epoch,
                entries,
            } => {
                change_thread_log(&storage, &mut session, thread_id, line, |log| {
                    log.epoch = *epoch;
                    log.entries = entries.clone();
                    log.snapshot_seq = None;
                })?;
                continue;
            }
            Step::ChangeEnvironmentIndex { changes } => {
                stored_index(&storage, line)?.change(changes, now);
                session.environment_index_changed();
                continue;
            }
            Step::PruneEnvironmentIndex { retained_from_seq } => {
                stored_index(&storage, line)?
                    .changes
                    .retain(|change| change.seq >= *retained_from_seq);
                continue;
            }
            Step::ReplaceEnvironmentIndex { epoch, changes } => {
                *stored_index(&storage, line)? = EnvironmentIndex::new(*epoch, changes, now);
                session.environment_index_changed();
                continue;
            }
            Step::Action {
                action: Action::DropTransport,
            } => {
                // Whatever the session still had to send is lost with the transport.
                session = connect();
                closed = false;
                continue;
            }
            Step::Action {
                action: Action::AdvanceClock { millis },
            } => {
                now = Timestamp::from_unix_millis(now.unix_millis() + millis)
                    .ok_or(format!("line {line}: the clock left years 0000 to 9999"))?;
                continue;
            }
            Step::ClientEvent { .. }
            | Step::ClientThreadLog { .. }
            | Step::Action {
                action:
                    Action::Request { .. }
                    | Action::Subscribe { .. }
                    | Action::SubscribeEnvironmentIndex
                    | Action::LoadOlder { .. }
                    | Action::Unsubscribe { .. }
                    | Action::AttachTerminal { .. }
                    | Action::TerminalInput { .. }
                    | Action::ResizeTerminal { .. },
            } => continue,
        };
        let mut output = session.poll_output();
        if output.is_none() && session.owes_answers() {
            let (id, outcome) = storage.borrow_mut().begun.pop_front().expect("one is owed");
            session.answer_later(id, outcome);
            output = session.poll_output();
        }
        match output.map(observe) {
            Some(observed) if observed == expected => closed = observed == Observed::Closed,
            Some(observed) => {
                return Err(format!(
                    "line {line}: expected {expected:?}, but the server did {observed:?}"
                ));
            }
            None => {
                return Err(format!(
                    "line {line}: expected {expected:?}, but the server did nothing"
                ));
            }
        }
    }
    let unused = storage.borrow().outcomes.len();
    if unused > 0 {
        return Err(format!("{unused} of the setup's outcomes were never used"));
    }
    match session.poll_output() {
        Some(output) => Err(format!(
            "after the last step, the server did {:?}",
            observe(output)
        )),
        None => Ok(()),
    }
}
