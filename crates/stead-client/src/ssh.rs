//! Reaching a remote Steady through `ssh <dest> steady bridge`.

use std::ffi::OsString;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use stead_protocol::handshake::Build;

use crate::{Connection, lock};

/// What an SSH Route runs on the remote machine unless it says otherwise.
const DEFAULT_REMOTE_COMMAND: &str = "steady bridge";

/// The exit code of `steady bridge` when no Steady could be started (`EX_UNAVAILABLE`), which
/// `ssh` passes on.
const NO_STEADY_EXIT_CODE: i32 = 69;

/// The exit code of a shell that found the command but couldn't run it. `docker exec` before
/// Docker 28 also exits with it when the container doesn't have the command.
const COMMAND_NOT_RUN_EXIT_CODE: i32 = 126;

/// The exit code of a shell that didn't find the command, and of `docker exec` since Docker 28.
const COMMAND_NOT_FOUND_EXIT_CODE: i32 = 127;

/// Where the install hint sends the user.
const INSTALL_DOCS_URL: &str = "https://github.com/soodoh/stead#readme";

/// How long `ssh` may take to exit once its connection has ended, before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// How long the rest of `stderr` may take to arrive once `ssh` has exited. Something it left
/// running, such as a ControlMaster, can hold it open for good.
const STDERR_GRACE: Duration = Duration::from_secs(2);

/// How much is kept of the start of `stdout`, when it isn't frames, and of the end of `stderr`.
const OUTPUT_LEN: usize = 4 * 1024;

unsafe extern "C" {
    /// POSIX `setsid`, which fails only in the leader of a process group. `pid_t` is an i32 on
    /// every target Stead builds for.
    safe fn setsid() -> i32;
    /// POSIX `kill`, which signals a whole process group when `pid` is negative.
    safe fn kill(pid: i32, signal: i32) -> i32;
}

/// `SIGKILL`, which has this number on every target Stead builds for.
const SIGKILL: i32 = 9;

/// A Route to a remote Steady over SSH. It runs the system's `ssh`, so the user's ssh config,
/// ProxyJump, agent and ControlMaster all apply, with `steady bridge` or another remote command
/// that ends at Steady.
///
/// `ssh` runs again and again behind an app that owns the terminal, so it can't ask for a password
/// or whether to trust a new host: it fails instead. It runs in a session without a terminal, so
/// that this also holds for the `ssh` it starts for a ProxyJump host, which its options don't reach.
///
/// It also overrides what the ssh config says about these:
/// - `RequestTTY` and `RemoteCommand`, which can't go with a command that carries frames.
/// - `ControlMaster`: it shares the connection of a master that is there, but never becomes one. A
///   master outlives its own command while other sessions use it, so the end of the bridge would
///   go unseen, and killing it would end those sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshRoute {
    dest: String,
    remote_command: String,
    program: OsString,
}

impl SshRoute {
    /// What an SSH Route runs on the remote machine unless overridden with
    /// [`with_remote_command`](Self::with_remote_command).
    pub const DEFAULT_REMOTE_COMMAND: &str = DEFAULT_REMOTE_COMMAND;

    /// A Route to `dest`, which is what `ssh` takes: a host or an alias from the ssh config,
    /// optionally with a user, or an `ssh://` URL.
    pub fn new(dest: impl Into<String>) -> Self {
        Self {
            dest: dest.into(),
            remote_command: DEFAULT_REMOTE_COMMAND.to_owned(),
            program: "ssh".into(),
        }
    }

    /// The destination passed to `ssh`.
    pub fn dest(&self) -> &str {
        &self.dest
    }

    /// The remote command passed to `ssh` (`steady bridge` by default).
    pub fn remote_command(&self) -> &str {
        &self.remote_command
    }

    /// The same Route with a remote command in place of `steady bridge`, such as `docker exec -i
    /// steady steady bridge` or one with the full path of `steady`. It goes to `ssh` as written,
    /// and the login shell on the remote machine runs it.
    #[must_use]
    pub fn with_remote_command(self, remote_command: impl Into<String>) -> Self {
        Self {
            remote_command: remote_command.into(),
            ..self
        }
    }

    /// The same Route with another program in place of the `ssh` on `PATH`. It must take the
    /// same arguments.
    #[must_use]
    pub fn with_program(self, program: impl Into<OsString>) -> Self {
        Self {
            program: program.into(),
            ..self
        }
    }

    /// Runs `ssh`, whose stdio is the connection. `build` is the client's own, which the install
    /// hint asks for.
    ///
    /// The client stops with [`ClientEvent::Unreachable`](crate::ClientEvent::Unreachable) when
    /// the bridge says that no Steady could be started, or when the remote machine has no
    /// `steady`. When `ssh` ends in any other way, the connection just drops.
    pub fn connect(&self, build: &Build) -> io::Result<Connection> {
        // One socket for both directions, so that shutting it down ends a blocked read and a
        // blocked write here, and lets `ssh` finish by itself.
        let (ours, theirs) = UnixStream::pair()?;
        let stdout = ours.try_clone()?;
        let connection = Connection::unix(ours)?;
        let mut command = Command::new(&self.program);
        command
            // Without a terminal on the remote side, which would change the bytes.
            .arg("-T")
            .args(["-o", "BatchMode=yes"])
            .args(["-o", "ControlMaster=no"])
            .args(["-o", "RemoteCommand=none"])
            .arg("--")
            .args([&self.dest, &self.remote_command])
            .stdin(OwnedFd::from(theirs.try_clone()?))
            .stdout(OwnedFd::from(theirs))
            .stderr(Stdio::piped())
            // Without a terminal, `ssh` would ask in a window instead.
            .env("SSH_ASKPASS_REQUIRE", "never");
        // SAFETY: the closure runs between fork and exec, and only calls `setsid`, which is
        // async-signal-safe, and reads `errno`.
        unsafe {
            command.pre_exec(|| match setsid() {
                -1 => Err(io::Error::last_os_error()),
                _ => Ok(()),
            });
        }
        let mut child = command.spawn()?;
        // It has the other end of the socket. Kept here, that would hide the end of `ssh`.
        drop(command);
        let stderr = StderrTail::follow(child.stderr.take().expect("stderr is piped"));
        let bridge = Bridge {
            stdout,
            child,
            stderr,
            route: self.clone(),
            version: build.version.clone(),
        };
        Ok(Connection {
            why_final: Box::new(move |output| bridge.why_final(output)),
            ..connection
        })
    }
}

/// A running `ssh`.
struct Bridge {
    /// This end of its stdio.
    stdout: UnixStream,
    child: Child,
    stderr: StderrTail,
    route: SshRoute,
    version: String,
}

impl Drop for Bridge {
    /// The client also stops reading when the server breaks the protocol, before the end.
    fn drop(&mut self) {
        wait_or_kill(&mut self.child);
    }
}

impl Bridge {
    /// Why this Route can't work, as the exit code of `ssh` tells. `output` is what arrived instead
    /// of frames, such as the words of `docker exec`, which reports its failures on `stdout`.
    fn why_final(mut self, output: &[u8]) -> Option<String> {
        // Nothing more goes to `ssh`, so a bridge that does work ends too. It fails only when the
        // socket is already shut down or gone.
        let _ = self.stdout.shutdown(std::net::Shutdown::Write);
        let code = wait_or_kill(&mut self.child)?;
        let SshRoute {
            dest,
            remote_command,
            ..
        } = &self.route;
        // The exit code doesn't say which one, but the output does.
        let or_another = if remote_command == DEFAULT_REMOTE_COMMAND {
            ""
        } else {
            ", or another program in the command,"
        };
        let or_not_run = if code == COMMAND_NOT_RUN_EXIT_CODE {
            ", or couldn't be run"
        } else {
            ""
        };
        let mut reason = match code {
            NO_STEADY_EXIT_CODE => format!("no Steady could be started on {dest}"),
            COMMAND_NOT_RUN_EXIT_CODE | COMMAND_NOT_FOUND_EXIT_CODE => format!(
                "`{remote_command}` failed on {dest}: `steady`{or_another} wasn't found on the \
                 SSH session's PATH{or_not_run}. It may be installed elsewhere on {dest}: if so, \
                 give this Route a remote command with the full path. If not, install Stead {} \
                 there: {INSTALL_DOCS_URL}",
                self.version
            ),
            _ => return None,
        };
        for words in [self.start_of_stdout(output), self.stderr.read()] {
            let words = printable(&words);
            if !words.is_empty() {
                reason.push('\n');
                reason.push_str(&words);
            }
        }
        Some(reason)
    }

    /// The start of `stdout`: the `output` that has been read, and what else is there now that
    /// `ssh` has exited.
    fn start_of_stdout(&self, output: &[u8]) -> Vec<u8> {
        let mut stdout = output.to_vec();
        // Something `ssh` left running can hold the other end open for good.
        if self.stdout.set_nonblocking(true).is_ok() {
            // It fails where nothing more is there, and keeps what it has read.
            let _ = (&self.stdout)
                .take(OUTPUT_LEN as u64)
                .read_to_end(&mut stdout);
        }
        stdout.truncate(OUTPUT_LEN);
        stdout
    }
}

/// Text without the space around it and anything that could control a terminal.
fn printable(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .replace(|c: char| c.is_control() && c != '\n', "")
        .trim()
        .to_owned()
}

/// Waits for an `ssh` whose connection has ended, and kills it with all it started if it takes too
/// long. It gives the exit code if `ssh` exited by itself.
fn wait_or_kill(child: &mut Child) -> Option<i32> {
    let deadline = Instant::now() + EXIT_GRACE;
    loop {
        if let Some(status) = child.try_wait().ok()? {
            return status.code();
        }
        if Instant::now() >= deadline {
            // Its network may be gone, and then it could hang for many minutes. It leads a process
            // group, whose id can't have a new owner before `ssh` is waited for.
            if let Ok(pid) = i32::try_from(child.id()) {
                kill(-pid, SIGKILL);
            }
            return child.wait().ok()?.code();
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// The last of what `ssh` and the remote command wrote to `stderr`.
struct StderrTail {
    tail: Arc<Mutex<Vec<u8>>>,
    ended: Receiver<()>,
}

impl StderrTail {
    /// Reads `stderr` to its end on a thread of its own, so that `ssh` never blocks on it.
    fn follow(stderr: ChildStderr) -> Self {
        let tail = Arc::new(Mutex::new(Vec::new()));
        let (reading, ended) = mpsc::channel();
        let to_keep = Arc::clone(&tail);
        thread::Builder::new()
            .name("stead-client-stderr".to_owned())
            .spawn(move || keep_tail(stderr, &to_keep, reading))
            .expect("the OS can start a thread");
        Self { tail, ended }
    }

    /// What is there now that `ssh` has exited.
    fn read(&self) -> Vec<u8> {
        // Either way, what has arrived is there.
        let _ = self.ended.recv_timeout(STDERR_GRACE);
        lock(&self.tail).clone()
    }
}

/// Reads `stderr` until it ends, and keeps the last [`OUTPUT_LEN`] bytes in `tail`. Dropping
/// `_reading` tells that it has ended.
fn keep_tail(mut stderr: ChildStderr, tail: &Mutex<Vec<u8>>, _reading: Sender<()>) {
    let mut buf = [0; 1024];
    while let Ok(read @ 1..) = stderr.read(&mut buf) {
        let mut tail = lock(tail);
        tail.extend_from_slice(&buf[..read]);
        let excess = tail.len().saturating_sub(OUTPUT_LEN);
        tail.drain(..excess);
    }
}
