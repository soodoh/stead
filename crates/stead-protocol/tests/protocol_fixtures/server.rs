//! Plays a script against the server session, with in-memory storage traits and hooks.

use std::cell::{RefCell, RefMut};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use serde_json::Value;
use stead_protocol::codec::Frame;
use stead_protocol::environment_index::{IndexChange, IndexRecords};
use stead_protocol::handshake::Build;
use stead_protocol::request::{DEDUPE_WINDOW, Outcome, RequestBody, ResponseBody};
use stead_protocol::server::{
    BuildMismatchDecision, BuildMismatchPolicy, DEFAULT_SNAPSHOT_CHUNK_BYTES, DedupeKey,
    DedupeStore, EnvironmentIndexHead, EnvironmentIndexSnapshot, EnvironmentIndexSource, Listener,
    Output, Principal, RecordedIndexChange, RecordedResponse, RequestHandler, ServerConfig,
    ServerSession, ThreadLogHead, ThreadLogSnapshot, ThreadLogSource,
};
use stead_protocol::stream::{Cursor, Epoch};
use stead_protocol::thread_log::{Entry, Items, ThreadId, fold};
use stead_protocol::{ControlFrame, Timestamp};

use crate::script::{Action, ListenerSetup, PolicyAnswer, Script, Step, ThreadLogSetup};

/// Steady core in memory: the hooks, answering as the script's setup says, and the
/// storage, which outlives each connection.
struct InMemorySteady {
    answer: PolicyAnswer,
    storage: Rc<RefCell<Storage>>,
}

#[derive(Default)]
struct Storage {
    count: u64,
    dedupe: HashMap<DedupeKey, RecordedResponse>,
    thread_logs: HashMap<ThreadId, ThreadLogSetup>,
    environment_index: Option<EnvironmentIndex>,
    outcomes: VecDeque<Outcome>,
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
        let entries = log.entries.iter().filter(|entry| entry.seq <= cursor.seq);
        let items = entries.fold(Items::new(), fold);
        Some(ThreadLogSnapshot { cursor, items })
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

impl BuildMismatchPolicy for InMemorySteady {
    fn local_build_mismatch(&mut self, _client_build: &Build) -> BuildMismatchDecision {
        match self.answer {
            PolicyAnswer::Refuse => BuildMismatchDecision::Refuse,
            PolicyAnswer::ReExec => BuildMismatchDecision::ReExec,
        }
    }
}

impl DedupeStore for InMemorySteady {
    fn recorded_response(&mut self, key: &DedupeKey) -> Option<RecordedResponse> {
        self.storage.borrow().dedupe.get(key).cloned()
    }
}

impl RequestHandler for InMemorySteady {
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
    Closed,
}

fn observe(output: Output) -> Observed {
    match output {
        Output::Send(Frame::Control(frame)) => Observed::Sent(serde_json::to_value(frame).unwrap()),
        Output::Send(Frame::Stream { stream_id, .. }) => {
            panic!("no script step expects a stream frame yet (stream {stream_id})")
        }
        Output::Close => Observed::Closed,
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
    };
    let storage = Rc::new(RefCell::new(Storage {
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
        ..Storage::default()
    }));
    let connect = || {
        let steady = InMemorySteady {
            answer: script.setup.build_mismatch_policy,
            storage: Rc::clone(&storage),
        };
        ServerSession::new(config.clone(), setup.nonce, steady)
    };
    let mut session = connect();
    let mut now = script.setup.now;

    for (index, step) in script.steps.iter().enumerate() {
        // Line 1 is the setup.
        let line = index + 2;
        let expected = match step {
            Step::Server { frame } => Observed::Sent(frame.clone()),
            Step::ServerCloses => Observed::Closed,
            Step::Client { frame } => {
                if let Some(output) = session.poll_output() {
                    return Err(format!(
                        "line {line}: the server did {:?} before the client's frame",
                        observe(output)
                    ));
                }
                let frame: ControlFrame = serde_json::from_value(frame.clone())
                    .map_err(|err| format!("line {line}: not a control frame: {err}"))?;
                session.handle_frame(Frame::Control(frame), now);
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
            | Step::Action {
                action:
                    Action::Request { .. }
                    | Action::Subscribe { .. }
                    | Action::SubscribeEnvironmentIndex
                    | Action::Unsubscribe { .. },
            } => continue,
        };
        match session.poll_output().map(observe) {
            Some(observed) if observed == expected => {}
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
