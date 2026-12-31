//! An end-to-end harness: the real `stead` and `steady` on an isolated `STEAD_HOME`, with
//! `stead-fake-harness` on `PATH` as `claude`, and `stead-size-echo` for its Terminals.
//!
//! Every other Harness's binary on that `PATH` is a stub that fails. Steady runs what it finds
//! there, `agy usage` as soon as it starts, so a Harness installed on the machine would otherwise
//! run in the test, and outlive the Steady that the test kills.
//!
//! Everything started through an [`E2e`] ends when it is dropped, detached processes such
//! as Steady and its holders included.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use stead_cli::connect::{
    Connections, LocalConnectConfig, StartOutput, StartSpawnError, SteadyLauncher,
};
use stead_fake_harness::{ENV_SCENARIO_JSON, ENV_SCENARIO_PATH, ENV_STDIN_LOG, Scenario};
use stead_protocol::handshake::Build;

use super::{PATIENCE, Scratch, wait_for_within};

/// The binary of every Harness in `stead-harness`'s catalogue but `claude`. A test asks Steady
/// for its Harnesses, and fails when this misses one.
const STUBBED_HARNESSES: &[&str] = &[
    "pi",
    "agy",
    "gemini",
    "opencode",
    "copilot",
    "grok",
    "freehand",
    "amp-acp",
    "codex-acp",
    "cursor-agent",
    "muse",
    "kiro-cli",
    "fx",
    "devin",
    "droid",
    "kimi",
    "omp",
];

/// The real binaries, which cargo builds side by side.
#[derive(Clone, Debug)]
struct Binaries {
    stead: PathBuf,
    steady: PathBuf,
    fake_harness: PathBuf,
    size_echo: PathBuf,
}

impl Binaries {
    /// The binaries in `dir`, or a message naming the first one that isn't built, or saying
    /// that `steady` is from another commit.
    fn beside(dir: &Path) -> Result<Self, String> {
        let find = |name: &str| {
            let path = dir.join(name);
            if path.is_file() {
                return Ok(path);
            }
            Err(format!(
                "`{name}` is not built: there is no {}. {REBUILD}",
                path.display()
            ))
        };
        let binaries = Self {
            stead: find("stead")?,
            steady: find("steady")?,
            fake_harness: find("stead-fake-harness")?,
            size_echo: find("stead-size-echo")?,
        };
        check_commit(&binaries.steady)?;
        Ok(binaries)
    }
}

/// How to mend the binaries that [`Binaries::beside`] refuses.
const REBUILD: &str = "End-to-end tests run the real binaries; build them and run these tests \
                       with `mise run test -- -p stead-cli`.";

/// Fails when `steady` was built from another commit than these tests. After a commit, testing
/// `stead-cli` alone rebuilds `stead` but not `steady`, and the two refuse each other with
/// `build mismatch`.
///
/// It can't see a `steady` that is stale only by uncommitted changes, which has the same commit.
fn check_commit(steady: &Path) -> Result<(), String> {
    // By path, so that one test's stub `steady` doesn't decide for the real one.
    static CHECKED: Mutex<BTreeMap<PathBuf, Result<(), String>>> = Mutex::new(BTreeMap::new());
    CHECKED
        .lock()
        .unwrap()
        .entry(steady.to_owned())
        .or_insert_with(|| {
            let shown = steady.display();
            let output = Command::new(steady)
                .arg("--build")
                .output()
                .map_err(|error| format!("cannot run `{shown} --build`: {error}. {REBUILD}"))?;
            let build: Build = serde_json::from_slice(&output.stdout).map_err(|_| {
                format!("`{shown} --build` printed no build: {output:?}. {REBUILD}")
            })?;
            let ours = env!("STEAD_GIT_SHA");
            if build.git_sha == ours {
                return Ok(());
            }
            Err(format!(
                "`steady` is stale: {shown} is built from commit {}, and these tests from commit \
                 {ours}. {REBUILD}",
                build.git_sha
            ))
        })
        .clone()
}

/// The environment that isolates every process of one [`E2e`].
#[derive(Clone)]
struct Isolation {
    stead_home: PathBuf,
    user_home: PathBuf,
    path: OsString,
}

impl Isolation {
    fn command(&self, program: impl AsRef<OsStr>) -> Command {
        let mut command = Command::new(program);
        command
            .env("STEAD_HOME", &self.stead_home)
            .env("HOME", &self.user_home)
            .env("PATH", &self.path)
            // No test shows anything on the desktop it runs on.
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent");
        for variable in [
            "XDG_RUNTIME_DIR",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CONFIG_HOME",
            // A test run inside a Stead Terminal would otherwise act on the owner's Thread or
            // Project.
            "STEAD_THREAD",
            "STEAD_PROJECT",
            // These would override the scenario in `STEAD_HOME`.
            ENV_SCENARIO_JSON,
            ENV_SCENARIO_PATH,
            ENV_STDIN_LOG,
        ] {
            command.env_remove(variable);
        }
        command
    }
}

/// Runs the real `steady start` in an [`Isolation`], for `stead`'s library in this process.
struct IsolatedLauncher {
    steady: PathBuf,
    isolation: Isolation,
}

impl SteadyLauncher for IsolatedLauncher {
    fn start_steady(&mut self) -> Result<StartOutput, StartSpawnError> {
        let path = self.steady.clone();
        match self.isolation.command(&path).arg("start").output() {
            Ok(output) => Ok(StartOutput {
                path,
                status_code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            }),
            Err(source) => Err(StartSpawnError { path, source }),
        }
    }
}

/// A child process that is killed and reaped when dropped.
pub struct Process(Child);

impl Deref for Process {
    type Target = Child;

    fn deref(&self) -> &Child {
        &self.0
    }
}

impl DerefMut for Process {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // It fails only when the child has already exited.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One isolated Environment for the real binaries. Drop every connection to it first: one
/// that outlives it would start Steady again.
pub struct E2e {
    binaries: Binaries,
    isolation: Isolation,
    scratch: Scratch,
}

impl E2e {
    /// An Environment with no Steady running yet. It fails the test, naming the binary, when
    /// `steady`, `stead-fake-harness` or `stead-size-echo` isn't built beside `stead`, or when
    /// `steady` is from another commit.
    pub fn new(name: &str) -> Self {
        let stead = Path::new(env!("CARGO_BIN_EXE_stead"));
        Self::with_binaries_in(stead.parent().unwrap(), name)
    }

    /// Like [`new`](Self::new), with the binaries in `dir`.
    pub fn with_binaries_in(dir: &Path, name: &str) -> Self {
        let binaries = Binaries::beside(dir).unwrap_or_else(|missing| panic!("{missing}"));
        let scratch = Scratch::new(name);
        let bin = scratch.root.join("bin");
        let user_home = scratch.root.join("user");
        for dir in [&bin, &user_home, &scratch.home()] {
            fs::create_dir(dir).unwrap();
        }
        symlink(&binaries.fake_harness, bin.join("claude")).unwrap();
        // Links, not scripts: running a file that was just written can fail with `ETXTBSY`.
        for harness in STUBBED_HARNESSES {
            symlink("/usr/bin/false", bin.join(harness)).unwrap();
        }
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths([bin].into_iter().chain(std::env::split_paths(&inherited)));
        Self {
            binaries,
            isolation: Isolation {
                stead_home: scratch.home(),
                user_home,
                path: path.unwrap(),
            },
            scratch,
        }
    }

    /// The isolated `STEAD_HOME`.
    pub fn home(&self) -> PathBuf {
        self.scratch.home()
    }

    /// Scripts every `claude` started from here on.
    pub fn script_claude(&self, scenario: &Scenario) {
        let script = serde_json::to_vec(scenario).unwrap();
        fs::write(self.home().join("fake-harness.json"), script).unwrap();
    }

    /// Writes Steady's settings, `steady.toml`, for the Steady that starts next.
    pub fn steady_settings(&self, toml: &str) {
        let config = self.home().join("config");
        fs::create_dir_all(&config).unwrap();
        fs::write(config.join("steady.toml"), toml).unwrap();
    }

    /// Runs `program`, found on the isolated `PATH`, in the isolated environment.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Command {
        self.isolation.command(program)
    }

    /// The real `stead`, which finds the real `steady` beside it.
    pub fn stead(&self) -> Command {
        self.command(&self.binaries.stead)
    }

    /// The real `steady`.
    pub fn steady(&self) -> Command {
        self.command(&self.binaries.steady)
    }

    /// The real `stead-fake-harness` binary.
    pub fn fake_harness(&self) -> &Path {
        &self.binaries.fake_harness
    }

    /// The real `stead-size-echo` binary, which prints its terminal's size and echoes its
    /// input lines.
    pub fn size_echo(&self) -> &Path {
        &self.binaries.size_echo
    }

    /// Starts a detached `steady hold --pty` Terminal holder inside this isolated `STEAD_HOME`
    /// and connects to it over holder protocol v1.
    pub fn spawn_pty_holder(
        &self,
        id: &str,
        columns: u16,
        rows: u16,
        program: &str,
        args: &[&str],
    ) -> PtyHolder {
        let socket = self.home().join("run").join(format!("{id}.sock"));
        let spool = self.home().join("state").join(format!("{id}.spool"));
        for dir in [socket.parent().unwrap(), spool.parent().unwrap()] {
            fs::create_dir_all(dir).unwrap();
        }
        let mut command = self.steady();
        command
            .args(["hold", "--id", id])
            .arg("--cwd")
            .arg(self.home())
            .arg("--socket")
            .arg(&socket)
            .arg("--spool")
            .arg(&spool)
            .args(["--pty", &format!("{columns}x{rows}"), "--", program])
            .args(args);
        let output = command.output().expect("steady hold starts");
        assert!(output.status.success(), "{output:?}");
        let started: Value = serde_json::from_slice(&output.stdout).unwrap();
        let pid = i32::try_from(started["pid"].as_i64().unwrap()).unwrap();
        let socket = PathBuf::from(started["socket"].as_str().unwrap());
        let stream = connect_holder(&socket);
        PtyHolder {
            pid,
            socket,
            stream,
            pending: Vec::new(),
            consumed: 0,
            snapshot_parts: Vec::new(),
            inputs: 0,
            requests: 0,
        }
    }

    /// Starts `stead-fake-harness --sign-in` inside a real detached `steady hold --pty`
    /// Terminal holder. When `scenario` is `Some`, it is passed via `--scenario-json` without
    /// overwriting `fake-harness.json`.
    pub fn spawn_sign_in_holder(
        &self,
        id: &str,
        columns: u16,
        rows: u16,
        scenario: Option<&Scenario>,
    ) -> PtyHolder {
        let program = self.fake_harness().to_str().unwrap().to_owned();
        let scenario_json = scenario.map(|it| serde_json::to_string(it).unwrap());
        let mut args = vec!["--sign-in"];
        if let Some(json) = &scenario_json {
            args.extend(["--scenario-json", json.as_str()]);
        }
        self.spawn_pty_holder(id, columns, rows, &program, &args)
    }

    /// Starts `command` with its stdio piped, to be killed when the result is dropped.
    pub fn spawn(&self, mut command: Command) -> Process {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Process(command.spawn().expect("the command starts"))
    }

    /// Connects `stead`'s library, in this process, to the real Steady, starting it if need
    /// be. Give the result to an [`AppDriver`](super::app_driver::AppDriver) to run an app
    /// end to end.
    pub fn connect(&self) -> Connections {
        let config = LocalConnectConfig::from_env()
            .with_socket_path(self.scratch.socket())
            .with_launcher(IsolatedLauncher {
                steady: self.binaries.steady.clone(),
                isolation: self.isolation.clone(),
            });
        Connections::connect_local(config).unwrap_or_else(|error| panic!("{error}"))
    }

    /// The pid of the Steady that started last, from its log.
    pub fn steady_pid(&self) -> i32 {
        let log = fs::read_to_string(self.home().join("state/steady.log"))
            .expect("Steady has started and logs");
        let pid = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["fields"]["message"] == "steady starting")
            .filter_map(|line| line["fields"]["pid"].as_i64())
            .next_back()
            .expect("Steady logs its pid when it starts");
        i32::try_from(pid).unwrap()
    }

    /// Kills every process on this `STEAD_HOME` with `kill`, and returns once none is left, or
    /// after `patience` with what is known of each one that is.
    pub fn end_processes_within(
        &self,
        patience: Duration,
        mut kill: impl FnMut(i32) -> io::Result<()>,
    ) -> Result<(), String> {
        let home = self.home();
        let mut kills = BTreeMap::new();
        let ended = wait_for_within(patience, || {
            // Each pass looks again, for what a process started just before it was killed.
            let left = processes_on(&home);
            for &pid in &left {
                kills.insert(pid, kill(pid));
            }
            left.is_empty().then_some(())
        });
        if ended.is_some() {
            return Ok(());
        }
        // The last pass gave up right after its kills, so give them a moment and look once more.
        thread::sleep(Duration::from_millis(5));
        let left = processes_on(&home);
        if left.is_empty() {
            return Ok(());
        }
        let mut error = format!("processes {left:?} outlived the end-to-end test:");
        for &pid in &left {
            let killed = match kills.get(&pid) {
                Some(Ok(())) => "sent".to_owned(),
                Some(Err(error)) => format!("failed: {error}"),
                // It appeared after the last pass, and is killed below.
                None => "sent after this look".to_owned(),
            };
            let process = describe(pid);
            error.push_str(&format!("\n  pid {pid}: {process}; SIGKILL {killed}"));
        }
        // Those that appeared since the last pass.
        for &pid in left.iter().filter(|pid| !kills.contains_key(pid)) {
            // The error above already fails the test.
            let _ = kill(pid);
        }
        Err(error)
    }
}

impl Drop for E2e {
    fn drop(&mut self) {
        if let Err(error) = self.end_processes_within(PATIENCE, try_kill) {
            // A second panic would abort the test before it reports the first.
            if thread::panicking() {
                eprintln!("{error}");
            } else {
                panic!("{error}");
            }
        }
    }
}

/// Holder protocol v1 frame limit (16 MiB).
const MAX_HOLDER_FRAME_LEN: usize = 16 * 1024 * 1024;

// Client-to-holder message tags (holder protocol v1).
const TAG_HELLO: u8 = 0;
const TAG_READ_FROM: u8 = 1;
const TAG_ACKNOWLEDGE: u8 = 2;
const TAG_WRITE_INPUT: u8 = 3;
const TAG_ATTACH: u8 = 7;
const TAG_RESIZE: u8 = 8;

// Holder-to-client message tags (holder protocol v1).
const TAG_WELCOME: u8 = 0;
const TAG_RECORD: u8 = 2;
const TAG_SNAPSHOT: u8 = 6;
const TAG_TERMINAL_OUTPUT: u8 = 7;
const TAG_TERMINAL_REPORT: u8 = 8;

// Spool record kinds (format v1).
const RECORD_INPUT_WRITTEN: u8 = 3;
const RECORD_EXIT: u8 = 4;

const EXIT_CODE: u8 = 0;
const EXIT_SIGNAL: u8 = 1;

/// How a [`PtyHolder`]'s child process exited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HolderExit {
    Code(i32),
    Signal(i32),
}

/// Message received from a [`PtyHolder`] over holder protocol v1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HolderEvent {
    Snapshot {
        columns: u16,
        rows: u16,
        resync: bool,
        bytes: Vec<u8>,
    },
    Output(Vec<u8>),
    Exit {
        seq: u64,
        status: HolderExit,
    },
}

/// A real detached `steady hold --pty` Terminal holder driven over holder protocol v1.
pub struct PtyHolder {
    pid: i32,
    socket: PathBuf,
    stream: UnixStream,
    pending: Vec<u8>,
    consumed: usize,
    snapshot_parts: Vec<u8>,
    inputs: u64,
    /// The number of the last `Attach` or `Resize`.
    requests: u64,
}

impl PtyHolder {
    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// Asks the holder for a screen snapshot followed by live output.
    pub fn attach(&mut self) {
        self.requests += 1;
        send_holder_frame(&mut self.stream, TAG_ATTACH, &self.requests.to_be_bytes());
    }

    /// Resizes the PTY and requests a fresh snapshot at the new size.
    pub fn resize(&mut self, columns: u16, rows: u16) {
        self.requests += 1;
        let mut body = Vec::with_capacity(12);
        body.extend_from_slice(&columns.to_be_bytes());
        body.extend_from_slice(&rows.to_be_bytes());
        body.extend_from_slice(&self.requests.to_be_bytes());
        send_holder_frame(&mut self.stream, TAG_RESIZE, &body);
    }

    /// Writes `bytes` to the PTY once under a fresh command id.
    pub fn write_input(&mut self, bytes: &[u8]) {
        self.inputs += 1;
        let command_id = format!("e2e-input-{}", self.inputs);
        let id_bytes = command_id.as_bytes();
        let mut body = Vec::with_capacity(4 + id_bytes.len() + bytes.len());
        body.extend_from_slice(&u32::try_from(id_bytes.len()).unwrap().to_be_bytes());
        body.extend_from_slice(id_bytes);
        body.extend_from_slice(bytes);
        send_holder_frame(&mut self.stream, TAG_WRITE_INPUT, &body);
    }

    /// Streams spool records after `cursor`.
    pub fn read_from(&mut self, cursor: u64) {
        send_holder_frame(&mut self.stream, TAG_READ_FROM, &cursor.to_be_bytes());
    }

    /// Acknowledges spool records up to `seq` (letting an exited holder stop).
    pub fn acknowledge(&mut self, seq: u64) {
        send_holder_frame(&mut self.stream, TAG_ACKNOWLEDGE, &seq.to_be_bytes());
    }

    /// Opens a fresh connection to the same running holder.
    pub fn reconnect(&mut self) {
        self.stream = connect_holder(&self.socket);
        self.pending.clear();
        self.consumed = 0;
        self.snapshot_parts.clear();
    }

    /// Reads the next decoded event, returning `None` if `timeout` elapses or the holder closes.
    pub fn next_event(&mut self, timeout: Duration) -> Option<HolderEvent> {
        let deadline = Instant::now() + timeout;
        loop {
            while let Some((tag, body)) = self.try_take_frame() {
                if let Some(event) = self.decode_event(tag, &body) {
                    return Some(event);
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            set_read_timeout(&self.stream, remaining);
            let mut chunk = [0; 64 * 1024];
            match self.stream.read(&mut chunk) {
                Ok(0) => return None,
                Ok(read) => {
                    if self.consumed > 0 {
                        self.pending.drain(..self.consumed);
                        self.consumed = 0;
                    }
                    self.pending.extend_from_slice(&chunk[..read]);
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    return None;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => panic!("holder socket read failed: {error}"),
            }
        }
    }

    fn try_take_frame(&mut self) -> Option<(u8, Vec<u8>)> {
        let rest = &self.pending[self.consumed..];
        let (prefix, after_prefix) = rest.split_first_chunk::<4>()?;
        let len = u32::from_be_bytes(*prefix) as usize;
        assert!(
            (1..=MAX_HOLDER_FRAME_LEN).contains(&len),
            "invalid holder protocol frame length {len}"
        );
        let frame = after_prefix.get(..len)?;
        let tag = frame[0];
        let body = frame[1..].to_vec();
        self.consumed += 4 + len;
        Some((tag, body))
    }

    fn decode_event(&mut self, tag: u8, body: &[u8]) -> Option<HolderEvent> {
        match tag {
            TAG_RECORD => {
                let (seq_bytes, rest) = body
                    .split_first_chunk::<8>()
                    .expect("record frame carries seq");
                let (&kind, payload) = rest.split_first().expect("record frame carries kind");
                let seq = u64::from_be_bytes(*seq_bytes);
                match kind {
                    RECORD_INPUT_WRITTEN => None,
                    RECORD_EXIT => {
                        let (&status_kind, rest) = payload
                            .split_first()
                            .expect("exit record carries status kind");
                        let (number_bytes, trailing) = rest
                            .split_first_chunk::<4>()
                            .expect("exit record carries status value");
                        assert!(trailing.is_empty(), "exit record has trailing bytes");
                        let number = i32::from_be_bytes(*number_bytes);
                        let status = match status_kind {
                            EXIT_CODE => HolderExit::Code(number),
                            EXIT_SIGNAL => HolderExit::Signal(number),
                            other => panic!("unknown exit status kind {other}"),
                        };
                        Some(HolderEvent::Exit { seq, status })
                    }
                    _ => None,
                }
            }
            TAG_SNAPSHOT => {
                let (header, bytes) = body
                    .split_first_chunk::<14>()
                    .expect("snapshot frame carries header");
                let columns = u16::from_be_bytes([header[0], header[1]]);
                let rows = u16::from_be_bytes([header[2], header[3]]);
                let resync = header[4] != 0;
                let more = header[5] != 0;
                self.snapshot_parts.extend_from_slice(bytes);
                if more {
                    return None;
                }
                Some(HolderEvent::Snapshot {
                    columns,
                    rows,
                    resync,
                    bytes: std::mem::take(&mut self.snapshot_parts),
                })
            }
            TAG_TERMINAL_OUTPUT => Some(HolderEvent::Output(body.to_vec())),
            TAG_TERMINAL_REPORT => None,
            other => panic!("unexpected holder message tag {other}"),
        }
    }
}

fn send_holder_frame(stream: &mut UnixStream, tag: u8, body: &[u8]) {
    let len = u32::try_from(1 + body.len()).unwrap();
    stream.write_all(&len.to_be_bytes()).unwrap();
    stream.write_all(&[tag]).unwrap();
    stream.write_all(body).unwrap();
}

fn set_read_timeout(stream: &UnixStream, timeout: Duration) {
    #[expect(
        clippy::disallowed_methods,
        reason = "ignores macOS closed-socket EINVAL while panicking on zero-duration and other errors"
    )]
    match stream.set_read_timeout(Some(timeout)) {
        Ok(()) => {}
        // macOS refuses socket options once the holder has closed the connection, even with
        // messages still buffered. Reads can't block then, so no timeout is needed.
        Err(err) if err.raw_os_error() == Some(libc::EINVAL) => {}
        Err(err) => panic!("cannot set holder socket read timeout: {err}"),
    }
}

fn connect_holder(socket: &Path) -> UnixStream {
    let mut stream = UnixStream::connect(socket).expect("connect to holder socket");
    set_read_timeout(&stream, PATIENCE);
    // Hello: protocol_version = 1 (u32), role = Steady (0u8).
    send_holder_frame(&mut stream, TAG_HELLO, &[0, 0, 0, 1, 0]);
    let mut len_buf = [0; 4];
    stream.read_exact(&mut len_buf).unwrap();
    let len = u32::from_be_bytes(len_buf) as usize;
    assert!(
        (5..=MAX_HOLDER_FRAME_LEN).contains(&len),
        "invalid holder handshake frame length {len}"
    );
    let mut frame = vec![0; len];
    stream.read_exact(&mut frame).unwrap();
    assert_eq!(
        frame[0], TAG_WELCOME,
        "expected Welcome, got tag {}",
        frame[0]
    );
    let version = u32::from_be_bytes(frame[1..5].try_into().unwrap());
    assert_eq!(version, 1, "expected holder protocol v1, got v{version}");
    stream
}

/// `kill -9`s a process this test started.
pub fn kill(pid: i32) {
    // It fails only when the process has gone.
    let _ = try_kill(pid);
}

fn try_kill(pid: i32) -> io::Result<()> {
    // SAFETY: kill(2) has no memory effects.
    match unsafe { libc::kill(pid, libc::SIGKILL) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// The state, parent and command of the process `pid`, and what it waits on in the kernel.
#[cfg(target_os = "linux")]
fn describe(pid: i32) -> String {
    let read = |file: &str| fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
    let text = |file: &str| String::from_utf8_lossy(&read(file)).trim().to_owned();
    let status = text("status");
    let field = |name: &str| {
        let value = status.lines().find_map(|line| line.strip_prefix(name));
        value.map_or("unknown", str::trim).to_owned()
    };
    let command = text("cmdline").replace('\0', " ");
    let command = if command.is_empty() {
        text("comm")
    } else {
        command
    };
    format!(
        "state {}, ppid {}, wchan {:?}, command {command:?}",
        field("State:"),
        field("PPid:"),
        text("wchan"),
    )
}

/// The state, parent and command of the process `pid`.
#[cfg(not(target_os = "linux"))]
fn describe(pid: i32) -> String {
    let output = Command::new("ps")
        .args(["-ww", "-o", "ppid=,stat=,command=", "-p", &pid.to_string()])
        .output()
        .expect("run ps");
    let line = String::from_utf8_lossy(&output.stdout);
    let mut words = line.split_whitespace();
    let (Some(ppid), Some(state)) = (words.next(), words.next()) else {
        return "state unknown: `ps` no longer lists it".to_owned();
    };
    let command = words.collect::<Vec<_>>().join(" ");
    format!("state {state}, ppid {ppid}, command {command:?}")
}

/// The running processes whose environment has `home` as `STEAD_HOME`. Every process that
/// Steady starts inherits it, however it detaches.
#[cfg(target_os = "linux")]
fn processes_on(home: &Path) -> Vec<i32> {
    use std::os::unix::ffi::OsStrExt;

    let variable = [b"STEAD_HOME=", home.as_os_str().as_bytes()].concat();
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| {
            let pid = entry.ok()?.file_name().to_str()?.parse().ok()?;
            // Unreadable for other users' processes, and empty for one that has exited.
            let environment = fs::read(format!("/proc/{pid}/environ")).ok()?;
            environment
                .split(|byte| *byte == 0)
                .any(|entry| entry == variable)
                .then_some(pid)
        })
        .collect()
}

/// The running processes whose environment has `home` as `STEAD_HOME`. Every process that
/// Steady starts inherits it, however it detaches.
#[cfg(not(target_os = "linux"))]
fn processes_on(home: &Path) -> Vec<i32> {
    // `-E` appends each process's environment to its command line.
    let output = Command::new("ps")
        .args(["-A", "-E", "-ww", "-o", "pid=,command="])
        .output()
        .expect("run ps");
    let variable = format!("STEAD_HOME={}", home.display());
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            words.any(|word| word == variable).then_some(pid)
        })
        .collect()
}
