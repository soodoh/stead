//! Shared test harness: an in-process Steady on a real Unix socket speaking
//! `stead-protocol`'s `ServerSession`, plus scratch-directory helpers.

#![allow(dead_code)]

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use stead_protocol::codec::length_prefixed;
use stead_protocol::handshake::{Build, Capabilities};
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError};
use stead_protocol::server::{
    BuildMismatchDecision, BuildMismatchPolicy, DEFAULT_SNAPSHOT_CHUNK_BYTES, DedupeKey,
    DedupeStore, Listener, Output, Principal, RecordedResponse, RequestHandler, ServerConfig,
    ServerSession, ThreadLogHead, ThreadLogSnapshot, ThreadLogSource,
};
use stead_protocol::stream::Cursor;
use stead_protocol::thread_log::{Entry, ThreadId};
use stead_protocol::{Nonce, Timestamp, Ulid};

pub const ENVIRONMENT_ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";

pub fn scratch_dir(name: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    // Keep paths short so Unix socket paths stay well below sun_path limits.
    let dir = std::env::temp_dir().join(format!(
        "sc-{name}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

pub struct Scratch {
    pub root: PathBuf,
}

impl Scratch {
    pub fn new(name: &str) -> Self {
        Self {
            root: scratch_dir(name),
        }
    }

    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    pub fn socket(&self) -> PathBuf {
        self.home().join("steady.sock")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[derive(Clone, Default)]
struct FakeSteadyCore;

impl BuildMismatchPolicy for FakeSteadyCore {
    fn local_build_mismatch(&mut self, _: &Build) -> BuildMismatchDecision {
        BuildMismatchDecision::Refuse
    }
}

impl DedupeStore for FakeSteadyCore {
    fn recorded_response(&mut self, _: &DedupeKey) -> Option<RecordedResponse> {
        None
    }
}

impl RequestHandler for FakeSteadyCore {
    fn handle_request(
        &mut self,
        _: Principal,
        body: RequestBody,
        _: Option<DedupeKey>,
        _: Timestamp,
    ) -> Outcome {
        Outcome::Error(RequestError {
            code: ErrorCode::UnknownRequest,
            message: format!("unexpected request in test: {body:?}"),
        })
    }
}

impl ThreadLogSource for FakeSteadyCore {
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
}

fn now() -> Timestamp {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    Timestamp::from_unix_millis(i64::try_from(millis).unwrap()).unwrap()
}

/// An in-process Unix-socket Steady speaking `stead-protocol`'s `ServerSession`.
pub struct MockSteady {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    streams: Arc<Mutex<Vec<UnixStream>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl MockSteady {
    pub fn start(socket_path: PathBuf, steady_build: Build) -> Self {
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let streams: Arc<Mutex<Vec<UnixStream>>> = Arc::new(Mutex::new(Vec::new()));
        let env_id: Ulid = ENVIRONMENT_ID.parse().unwrap();

        let stop_loop = Arc::clone(&stop);
        let streams_loop = Arc::clone(&streams);
        let accept_thread = thread::spawn(move || {
            let mut conns = Vec::new();
            while !stop_loop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        if let Ok(cloned) = stream.try_clone() {
                            streams_loop.lock().unwrap().push(cloned);
                        }
                        let build = steady_build.clone();
                        let stop_conn = Arc::clone(&stop_loop);
                        conns.push(thread::spawn(move || {
                            serve_connection(stream, env_id, build, stop_conn);
                        }));
                    }
                    Err(err) if err.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for handle in conns {
                let _ = handle.join();
            }
        });

        Self {
            socket_path,
            stop,
            streams,
            accept_thread: Some(accept_thread),
        }
    }

    /// Stops accepting connections, closes all active streams, and optionally removes the
    /// socket file.
    pub fn kill(mut self, remove_socket: bool) {
        self.shutdown(remove_socket);
    }

    fn shutdown(&mut self, remove_socket: bool) {
        self.stop.store(true, Ordering::Release);
        for stream in self.streams.lock().unwrap().drain(..) {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if remove_socket {
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

impl Drop for MockSteady {
    fn drop(&mut self) {
        self.shutdown(true);
    }
}

fn serve_connection(
    mut stream: UnixStream,
    environment_id: Ulid,
    build: Build,
    stop: Arc<AtomicBool>,
) {
    let config = ServerConfig {
        environment_id,
        build,
        capabilities: Capabilities::new(),
        listener: Listener::Local,
        snapshot_chunk_bytes: DEFAULT_SNAPSHOT_CHUNK_BYTES,
    };
    let mut session =
        ServerSession::new(config, Nonce::from_bytes([7; Nonce::LEN]), FakeSteadyCore);
    let mut decoder = length_prefixed::Decoder::new();
    let mut buf = [0; 4096];
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    loop {
        while let Some(output) = session.poll_output() {
            match output {
                Output::Send(frame) => {
                    let bytes = length_prefixed::encode(&frame).unwrap();
                    if stream.write_all(&bytes).is_err() {
                        return;
                    }
                }
                Output::Close => return,
            }
        }
        if stop.load(Ordering::Acquire) {
            return;
        }
        match stream.read(&mut buf) {
            Ok(0) => return,
            Ok(read) => {
                decoder.push(&buf[..read]);
                while let Ok(Some(frame)) = decoder.next_frame() {
                    session.handle_frame(frame, now());
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(_) => return,
        }
    }
}

pub fn write_script(path: &Path, contents: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}
