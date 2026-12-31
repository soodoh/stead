//! Persistent Device key storage behind [`DeviceKeyStore`]: generating one Ed25519 key per
//! install at mode `0600`, reloading the same key across Environments, rejecting corrupt files
//! without leaking key material, tightening restored permissions, concurrent generation safety,
//! and the in-memory store.

use std::fs::{self, Permissions};
use std::io::ErrorKind;
use std::net::TcpListener;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use stead_client::{
    Backoff, Client, ClientConfig, ClientEvent, DeviceKeyStore, DeviceSigner, Ed25519SigningKey,
    FileDeviceKeyStore, InMemoryDeviceKeyStore, WebSocketRoute, device_key_path,
};
use stead_protocol::codec::{Frame, websocket};
use stead_protocol::handshake::{
    Build, Capabilities, ClientKind, RejectReason, device_auth_challenge,
};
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
use stead_protocol::{Nonce, Timestamp, Ulid};
use tungstenite::Message;

fn scratch_dir(name: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "stead-device-key-{name}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn file_store_generates_mode_0600_key_once_and_reloads_the_same_key() {
    let dir = scratch_dir("roundtrip");
    let path = dir.join("nested/stead/device.key");
    let store = FileDeviceKeyStore::new(path.clone());

    assert!(store.load().unwrap().is_none());

    let generated = store.load_or_generate().unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );

    // Reloading through a fresh store returns the identical key.
    let reloaded = FileDeviceKeyStore::new(path.clone())
        .load()
        .unwrap()
        .expect("key exists on disk");
    assert_eq!(generated.public_key(), reloaded.public_key());

    let again = store.load_or_generate().unwrap();
    assert_eq!(generated.public_key(), again.public_key());

    // The single key signs distinct challenges for two different Environments.
    let env_a: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let env_b: Ulid = "01KCRT0000ENVB000000000002".parse().unwrap();
    let device_a: Ulid = "01KCRT0000DEVC000000000001".parse().unwrap();
    let device_b: Ulid = "01KCRT0000DEVC000000000002".parse().unwrap();
    let nonce = Nonce::from_bytes([0x5a; Nonce::LEN]);

    let challenge_a = device_auth_challenge(env_a, &nonce, device_a);
    let challenge_b = device_auth_challenge(env_b, &nonce, device_b);
    let sig_a = generated.sign(&challenge_a);
    let sig_b = reloaded.sign(&challenge_b);
    assert_ne!(sig_a, sig_b);
    assert!(generated.public_key().verify(&challenge_a, &sig_a));
    assert!(reloaded.public_key().verify(&challenge_b, &sig_b));
    assert!(!reloaded.public_key().verify(&challenge_a, &sig_b));

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn file_store_tightens_overly_open_permissions_on_load() {
    let dir = scratch_dir("tighten");
    let path = dir.join("device.key");
    let store = FileDeviceKeyStore::new(path.clone());
    let key = store.load_or_generate().unwrap();

    fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o644);

    let reloaded = store.load().unwrap().unwrap();
    assert_eq!(reloaded.public_key(), key.public_key());
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn file_store_rejects_corrupt_key_without_leaking_its_contents() {
    let dir = scratch_dir("corrupt");
    let path = dir.join("device.key");
    let secret_marker = "super-secret-corrupt-material-9876543210";
    fs::write(&path, secret_marker).unwrap();
    fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();

    let store = FileDeviceKeyStore::new(path);
    let err = store.load().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidData);
    assert!(!err.to_string().contains(secret_marker), "{err}");

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn file_store_rejects_symlinks_and_directories_without_mutating_permissions() {
    let dir = scratch_dir("non-regular");

    // A symlink must be rejected and must not alter its target's permissions.
    let target = dir.join("target.txt");
    fs::write(&target, "not-a-key").unwrap();
    fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
    let link = dir.join("device.key");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let err = FileDeviceKeyStore::new(link).load().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o644);

    // A directory must be rejected and keep its execute bit.
    let sub = dir.join("dir-as-key");
    fs::create_dir(&sub).unwrap();
    fs::set_permissions(&sub, Permissions::from_mode(0o755)).unwrap();
    let err = FileDeviceKeyStore::new(sub.clone()).load().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::InvalidInput);
    assert_eq!(fs::metadata(&sub).unwrap().mode() & 0o777, 0o755);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn concurrent_load_or_generate_agrees_on_one_key_and_leaves_no_temp_files() {
    let dir = scratch_dir("concurrent");
    let path = dir.join("stead/device.key");
    let threads = 8;
    let barrier = Arc::new(Barrier::new(threads));

    let handles: Vec<_> = (0..threads)
        .map(|_| {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let store = FileDeviceKeyStore::new(path);
                barrier.wait();
                store.load_or_generate().unwrap().public_key()
            })
        })
        .collect();

    let keys: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    for key in &keys[1..] {
        assert_eq!(key, &keys[0]);
    }
    let entries: Vec<_> = fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries, ["device.key"]);
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn in_memory_store_implements_device_key_store_for_tests_and_deterministic_keys() {
    let store: Box<dyn DeviceKeyStore> = Box::new(InMemoryDeviceKeyStore::new());
    assert!(store.load().unwrap().is_none());
    let first = store.load_or_generate().unwrap();
    let second = store.load().unwrap().unwrap();
    assert_eq!(first.public_key(), second.public_key());

    let seed = [0x9d; Ed25519SigningKey::SEED_LEN];
    let seeded = InMemoryDeviceKeyStore::with_key(Ed25519SigningKey::from_seed(seed));
    let expected = Ed25519SigningKey::from_seed(seed).public_key();
    let loaded: Arc<dyn DeviceSigner> = seeded.load().unwrap().unwrap();
    assert_eq!(loaded.public_key(), expected);
    assert_eq!(seeded.load_or_generate().unwrap().public_key(), expected);
}

#[test]
fn default_device_key_path_ends_with_device_key() {
    assert!(device_key_path().unwrap().ends_with("device.key"));
}

#[derive(Clone)]
struct WsSteady {
    device_id: Ulid,
    device: Arc<Mutex<RegisteredDevice>>,
}

impl BuildMismatchPolicy for WsSteady {
    fn local_build_mismatch(&mut self, _: &Build) -> BuildMismatchDecision {
        BuildMismatchDecision::Refuse
    }
}

impl DeviceRegistry for WsSteady {
    fn device(&mut self, device_id: Ulid) -> Option<RegisteredDevice> {
        (device_id == self.device_id).then(|| *self.device.lock().unwrap())
    }
}

impl PairingCodeStore for WsSteady {
    fn pairing_code(&mut self, _: &PairingCode) -> Option<StoredPairingCode> {
        None
    }

    fn record_wrong_pairing_attempt(&mut self, _: &PairingCode) {}

    fn pair_device(&mut self, _: &PairingCode, _: NewDevice, _: Timestamp) -> Option<Ulid> {
        None
    }
}

impl DedupeStore for WsSteady {
    fn recorded_response(&mut self, _: &DedupeKey) -> Option<RecordedResponse> {
        None
    }
}

impl RequestHandler for WsSteady {
    fn handle_request(
        &mut self,
        _: Principal,
        _: RequestBody,
        _: Option<DedupeKey>,
        _: Timestamp,
    ) -> Outcome {
        Outcome::Error(RequestError {
            code: ErrorCode::UnknownRequest,
            message: "unused".to_owned(),
            details: None,
        })
    }
}

impl ThreadLogSource for WsSteady {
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

impl EnvironmentIndexSource for WsSteady {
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

impl TerminalSource for WsSteady {
    fn attach_terminal(
        &mut self,
        _: TerminalViewId,
        _: &TerminalId,
        _: TerminalSize,
    ) -> Result<TerminalSnapshot, RequestError> {
        Err(RequestError {
            code: ErrorCode::UnknownTerminal,
            message: "unused".to_owned(),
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

fn serve_ws_once(
    listener: &TcpListener,
    config: ServerConfig,
    nonce: Nonce,
    steady: WsSteady,
    close_after_one_response: bool,
) {
    let (stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(25)))
        .unwrap();
    let mut socket = tungstenite::accept(stream).unwrap();
    let mut session = ServerSession::new(config, nonce, steady);
    let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
    let mut responses = 0usize;
    loop {
        while let Some(output) = session.poll_output() {
            match output {
                Output::Send(frame) => {
                    let is_response = matches!(
                        frame,
                        Frame::Control(stead_protocol::ControlFrame::Response(_))
                    );
                    let message = match websocket::encode(&frame).unwrap() {
                        websocket::Message::Text(text) => Message::text(text),
                        websocket::Message::Binary(bytes) => Message::binary(bytes),
                    };
                    socket.send(message).unwrap();
                    if is_response {
                        responses += 1;
                        if close_after_one_response && responses >= 1 {
                            let _ = socket.close(None);
                            return;
                        }
                    }
                }
                Output::Close => {
                    let _ = socket.close(None);
                    return;
                }
            }
        }
        let Ok(message) = socket.read() else {
            return;
        };
        let ws_message = match message {
            Message::Text(text) => websocket::Message::Text(text.to_string()),
            Message::Binary(bytes) => websocket::Message::Binary(bytes.to_vec()),
            Message::Close(_) => return,
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
        };
        let frame = websocket::decode(ws_message).unwrap();
        session.handle_frame(frame, now);
    }
}

#[test]
fn websocket_client_authenticates_with_device_key_reconnects_and_stops_when_revoked() {
    let dir = scratch_dir("ws-device-auth");
    let store = FileDeviceKeyStore::new(dir.join("device.key"));
    let signer = store.load_or_generate().unwrap();

    let environment_id: Ulid = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    let device_id: Ulid = "01KCRT0000DEVC000000000001".parse().unwrap();
    let build = Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    };
    let device = Arc::new(Mutex::new(RegisteredDevice {
        public_key: signer.public_key(),
        revoked: false,
    }));
    let steady = WsSteady {
        device_id,
        device: Arc::clone(&device),
    };
    let server_config = ServerConfig {
        environment_id,
        build: build.clone(),
        capabilities: Capabilities::new(),
        listener: Listener::WebSocket,
        snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
        outbound_queue_bytes: DEFAULT_OUTBOUND_QUEUE_BYTES,
    };

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = {
        let server_config = server_config.clone();
        let steady = steady.clone();
        thread::spawn(move || {
            // Connection 1: valid Device auth, answer one ping, then drop to force a reconnect.
            serve_ws_once(
                &listener,
                server_config.clone(),
                Nonce::from_bytes([0x11; Nonce::LEN]),
                steady.clone(),
                true,
            );
            // Connection 2: fresh nonce, still active -> answer one ping, then revoke and drop.
            serve_ws_once(
                &listener,
                server_config.clone(),
                Nonce::from_bytes([0x22; Nonce::LEN]),
                steady.clone(),
                true,
            );
            steady.device.lock().unwrap().revoked = true;
            // Connection 3: fresh nonce, now revoked -> rejected with device_revoked.
            serve_ws_once(
                &listener,
                server_config,
                Nonce::from_bytes([0x33; Nonce::LEN]),
                steady,
                false,
            );
        })
    };

    let route = WebSocketRoute::new(format!("ws://{addr}"));
    let config = ClientConfig::device(build, ClientKind::Stead, device_id, signer);
    let backoff = Backoff {
        initial: Duration::from_millis(5),
        max: Duration::from_millis(5),
    };
    let client = Client::with_dialer(config, backoff, move || Ok(route.connect()));
    let next = || {
        client
            .events()
            .recv_timeout(Duration::from_secs(25))
            .expect("client event")
    };

    assert_eq!(next(), ClientEvent::Connected { environment_id });
    let ping_1 = client.request(RequestBody::Ping);
    assert_eq!(
        next(),
        ClientEvent::Response {
            request_id: ping_1,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
    assert_eq!(next(), ClientEvent::Disconnected);

    // Reconnects with a fresh nonce and succeeds again.
    assert_eq!(next(), ClientEvent::Connected { environment_id });
    let ping_2 = client.request(RequestBody::Ping);
    assert_eq!(
        next(),
        ClientEvent::Response {
            request_id: ping_2,
            outcome: Outcome::Result(ResponseBody::Pong),
        }
    );
    assert_eq!(next(), ClientEvent::Disconnected);

    // After revocation, reconnect is refused with device_revoked and the client stops.
    assert_eq!(
        next(),
        ClientEvent::Rejected {
            reason: RejectReason::DeviceRevoked,
        }
    );

    drop(client);
    server.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}
