//! A smoke test over a real Unix socket: a small Steady built on the server session drops
//! the client's first connection before answering, and the client reconnects, re-sends its
//! request under the same `client_request_id`, and gets the response Steady recorded.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use stead_client::{Client, ClientConfig, ClientEvent, RequestId};
use stead_protocol::codec::{Frame, length_prefixed};
use stead_protocol::handshake::{Build, Capabilities, ClientKind};
use stead_protocol::pairing::PairingCode;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::server::{
    BuildMismatchDecision, BuildMismatchPolicy, DEFAULT_OUTBOUND_QUEUE_BYTES,
    DEFAULT_SNAPSHOT_CHUNK_BYTES, DedupeKey, DedupeStore, DeviceRegistry, EnvironmentIndexHead,
    EnvironmentIndexSnapshot, EnvironmentIndexSource, Listener, NewDevice, Output,
    PairingCodeStore, Principal, RecordedIndexChange, RecordedResponse, RegisteredDevice,
    RequestHandler, ServerConfig, ServerSession, StoredPairingCode, TerminalSnapshot,
    TerminalSource, TerminalViewId, ThreadLogHead, ThreadLogSnapshot, ThreadLogSource,
};
use stead_protocol::stream::Cursor;
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::{Entry, Items, ThreadId};
use stead_protocol::{ControlFrame, Nonce, Timestamp, Ulid};

const ENVIRONMENT_ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

fn build() -> Build {
    Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    }
}

/// Steady core with a counter, which `test_increment` adds to, and its dedupe store.
#[derive(Clone, Default)]
struct Steady(Arc<Mutex<Storage>>);

#[derive(Default)]
struct Storage {
    count: u64,
    dedupe: HashMap<DedupeKey, RecordedResponse>,
}

impl BuildMismatchPolicy for Steady {
    fn local_build_mismatch(&mut self, _: &Build) -> BuildMismatchDecision {
        BuildMismatchDecision::Refuse
    }
}

impl DeviceRegistry for Steady {
    fn device(&mut self, _: Ulid) -> Option<RegisteredDevice> {
        None
    }
}

impl PairingCodeStore for Steady {
    fn pairing_code(&mut self, _: &PairingCode) -> Option<StoredPairingCode> {
        None
    }

    fn record_wrong_pairing_attempt(&mut self, _: &PairingCode) {}

    fn pair_device(&mut self, _: &PairingCode, _: NewDevice, _: Timestamp) -> Option<Ulid> {
        None
    }
}

impl DedupeStore for Steady {
    fn recorded_response(&mut self, key: &DedupeKey) -> Option<RecordedResponse> {
        self.0.lock().unwrap().dedupe.get(key).cloned()
    }
}

impl RequestHandler for Steady {
    fn handle_request(
        &mut self,
        _: Principal,
        body: RequestBody,
        dedupe_key: Option<DedupeKey>,
        now: Timestamp,
    ) -> Outcome {
        let mut storage = self.0.lock().unwrap();
        if let Some(recorded) = dedupe_key.and_then(|key| storage.dedupe.get(&key)) {
            return recorded.outcome.clone();
        }
        let RequestBody::TestIncrement = body else {
            panic!("this Steady only applies test_increment, not {body:?}");
        };
        storage.count += 1;
        let outcome = Outcome::Result(ResponseBody::TestIncremented {
            count: storage.count,
        });
        if let Some(key) = dedupe_key {
            let recorded_at = now;
            let outcome = outcome.clone();
            storage.dedupe.insert(
                key,
                RecordedResponse {
                    recorded_at,
                    outcome,
                },
            );
        }
        outcome
    }
}

impl TerminalSource for Steady {
    fn attach_terminal(
        &mut self,
        _: TerminalViewId,
        _: &TerminalId,
        _: TerminalSize,
    ) -> Result<TerminalSnapshot, RequestError> {
        Err(RequestError {
            code: ErrorCode::UnknownTerminal,
            message: "this Steady has no Terminals".to_owned(),
            details: None,
        })
    }

    fn resize_terminal_view(&mut self, _: TerminalViewId, _: &TerminalId, _: TerminalSize) {}

    fn terminal_input(&mut self, _: TerminalViewId, _: &TerminalId, _: Vec<u8>) {}

    fn resync_terminal_view(
        &mut self,
        _: TerminalViewId,
        _: TerminalViewId,
        _: &TerminalId,
    ) -> Option<TerminalSnapshot> {
        None
    }

    fn detach_terminal(&mut self, _: TerminalViewId, _: &TerminalId) {}
}

impl ThreadLogSource for Steady {
    fn thread_log_head(&mut self, _: &ThreadId) -> Option<ThreadLogHead> {
        None
    }

    fn thread_log_entries_after(
        &mut self,
        _: &ThreadId,
        _: &Cursor,
        _: usize,
    ) -> Option<Vec<Entry>> {
        None
    }

    fn thread_log_snapshot(&mut self, _: &ThreadId) -> Option<ThreadLogSnapshot> {
        None
    }

    fn thread_log_items_at(&mut self, _: &ThreadId, _: &Cursor) -> Option<Items> {
        None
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

fn now() -> Timestamp {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    Timestamp::from_unix_millis(i64::try_from(millis).unwrap()).unwrap()
}

/// Serves one connection with a fresh server session. With `drop_answers`, it applies
/// requests but closes the connection instead of sending their responses.
fn serve(mut stream: UnixStream, steady: Steady, drop_answers: bool) {
    let config = ServerConfig {
        environment_id: ENVIRONMENT_ID.parse().unwrap(),
        build: build(),
        capabilities: Capabilities::new(),
        listener: Listener::Local,
        snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
        outbound_queue_bytes: DEFAULT_OUTBOUND_QUEUE_BYTES,
    };
    let mut session = ServerSession::new(config, Nonce::from_bytes([7; Nonce::LEN]), steady);
    let mut decoder = length_prefixed::Decoder::new();
    let mut buf = [0; 4096];
    loop {
        while let Some(output) = session.poll_output() {
            match output {
                Output::Send(frame) => {
                    if drop_answers && matches!(frame, Frame::Control(ControlFrame::Response(_))) {
                        return;
                    }
                    stream
                        .write_all(&length_prefixed::encode(&frame).unwrap())
                        .unwrap();
                }
                Output::Close => return,
            }
        }
        let read = match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        decoder.push(&buf[..read]);
        while let Some(frame) = decoder.next_frame().unwrap() {
            session.handle_frame(frame, now());
        }
    }
}

fn scratch_socket() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("stead-client-smoke-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("steady.sock")
}

fn next_event(client: &Client) -> ClientEvent {
    client
        .events()
        .recv_timeout(Duration::from_secs(25))
        .expect("the client emits an event")
}

#[test]
fn a_request_survives_a_dropped_unix_socket_connection_and_applies_once() {
    let path = scratch_socket();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();
    let steady = Steady::default();
    let server = {
        let steady = steady.clone();
        thread::spawn(move || {
            let (first, _) = listener.accept().unwrap();
            serve(first, steady.clone(), true);
            let (second, _) = listener.accept().unwrap();
            serve(second, steady, false);
        })
    };

    let client = Client::connect_unix(
        ClientConfig::local(build(), ClientKind::Stead),
        path.clone(),
    );
    let environment_id: Ulid = ENVIRONMENT_ID.parse().unwrap();
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected { environment_id }
    );
    let increment = client.request(RequestBody::TestIncrement);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    assert_eq!(
        next_event(&client),
        ClientEvent::Connected { environment_id }
    );
    assert_eq!(
        next_event(&client),
        ClientEvent::Response {
            request_id: increment,
            outcome: Outcome::Result(ResponseBody::TestIncremented { count: 1 }),
        }
    );
    let ping: RequestId = client.request(RequestBody::Ping);
    assert_eq!(
        next_event(&client),
        ClientEvent::Response {
            request_id: ping,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
    assert_eq!(steady.0.lock().unwrap().count, 1);

    drop(client);
    server.join().unwrap();
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}
