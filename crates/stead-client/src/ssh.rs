//! Reaching a remote Steady through `ssh <dest> steady bridge`.

use std::ffi::OsString;
use std::io::{self, Read};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use stead_protocol::handshake::Build;

use crate::{Connection, Unreachable, lock};

/// What an SSH Route runs on the remote machine unless it says otherwise.
const DEFAULT_REMOTE_COMMAND: &str = "steady bridge";

/// The exit code of `steady bridge` when no Steady could be started (`EX_UNAVAILABLE`), which
/// `ssh` passes on.
const NO_STEADY_EXIT_CODE: i32 = 69;

/// The exit code of a shell that didn't find the command, and of `docker exec`.
const COMMAND_NOT_FOUND_EXIT_CODE: i32 = 127;

/// Where the install hint sends the user.
const INSTALL_DOCS_URL: &str = "https://github.com/soodoh/stead#readme";

/// How long `ssh` may take to exit once its connection has ended, before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// How long the rest of `stderr` may take to arrive once `ssh` has exited. Something it left
/// running, such as a ControlMaster, can hold it open for good.
const STDERR_GRACE: Duration = Duration::from_secs(2);

/// How much of the end of `stderr` is kept.
const STDERR_TAIL_LEN: usize = 4 * 1024;

/// A Route to a remote Steady over SSH. It runs the system's `ssh`, so the user's ssh config,
/// ProxyJump, agent and ControlMaster all apply, with `steady bridge` or another remote command
/// that ends at Steady.
///
/// Two options override the ssh config, because `ssh` runs again and again behind an app that owns
/// the terminal:
/// - Batch mode: `ssh` fails where it would ask for a password or whether to trust a new host.
/// - It shares the connection of a ControlMaster that is there, but never becomes one. A master
///   outlives its own command while other sessions use it, so the end of the bridge would go
///   unseen, and killing it would end those sessions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshRoute {
    dest: String,
    remote_command: String,
    program: OsString,
}

impl SshRoute {
    /// A Route to `dest`, which is what `ssh` takes: a host or an alias from the ssh config,
    /// optionally with a user, or an `ssh://` URL.
    pub fn new(dest: impl Into<String>) -> Self {
        Self {
            dest: dest.into(),
            remote_command: DEFAULT_REMOTE_COMMAND.to_owned(),
            program: "ssh".into(),
        }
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
        let mut child = Command::new(&self.program)
            // Without a terminal on the remote side, even if the ssh config asks for one: it
            // would change the bytes.
            .arg("-T")
            .args(["-o", "BatchMode=yes", "-o", "ControlMaster=no", "--"])
            .args([&self.dest, &self.remote_command])
            .stdin(OwnedFd::from(theirs.try_clone()?))
            .stdout(OwnedFd::from(theirs))
            .stderr(Stdio::piped())
            .spawn()?;
        let stderr = StderrTail::follow(child.stderr.take().expect("stderr is piped"));
        let reader = BridgeReader {
            stdout,
            child,
            stderr,
            route: self.clone(),
            version: build.version.clone(),
        };
        Ok(Connection {
            reader: Box::new(reader),
            ..connection
        })
    }
}

/// Reads what the bridge sends. At the end it reaps `ssh`, and says why trying again is no use if
/// its exit code tells.
struct BridgeReader {
    stdout: UnixStream,
    child: Child,
    stderr: StderrTail,
    route: SshRoute,
    version: String,
}

impl Read for BridgeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let end = match self.stdout.read(buf) {
            Ok(read) if read > 0 => return Ok(read),
            end => end,
        };
        match self.why_final() {
            Some(reason) => Err(io::Error::other(Unreachable { reason })),
            None => end,
        }
    }
}

impl Drop for BridgeReader {
    /// The client also stops reading when the server breaks the protocol, before the end.
    fn drop(&mut self) {
        exit_code(&mut self.child);
    }
}

impl BridgeReader {
    /// Why this Route can't work, once `ssh` has exited.
    fn why_final(&mut self) -> Option<String> {
        let code = exit_code(&mut self.child)?;
        let SshRoute {
            dest,
            remote_command,
            ..
        } = &self.route;
        // The shell doesn't say which one in its exit code, but it does in `stderr`.
        let or_another = if remote_command == DEFAULT_REMOTE_COMMAND {
            ""
        } else {
            ", or another program in the command,"
        };
        let mut reason = match code {
            NO_STEADY_EXIT_CODE => format!("no Steady could be started on {dest}"),
            COMMAND_NOT_FOUND_EXIT_CODE => format!(
                "`{remote_command}` failed on {dest}: `steady`{or_another} wasn't found on the \
                 SSH session's PATH. It may be installed elsewhere on {dest}: if so, give this Route a remote \
                 command with the full path. If not, install Stead {} there: {INSTALL_DOCS_URL}",
                self.version
            ),
            _ => return None,
        };
        let stderr = self.stderr.read();
        if !stderr.is_empty() {
            reason.push('\n');
            reason.push_str(&stderr);
        }
        Some(reason)
    }
}

/// The exit code of an `ssh` whose connection has ended, or `None` if it had to be killed, was
/// killed or can't be waited for.
fn exit_code(child: &mut Child) -> Option<i32> {
    let deadline = Instant::now() + EXIT_GRACE;
    loop {
        if let Some(status) = child.try_wait().ok()? {
            return status.code();
        }
        if Instant::now() >= deadline {
            // Its network may be gone, and then it could hang for many minutes.
            let _ = child.kill();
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

    /// What is there now that `ssh` has exited, without anything that could control a terminal.
    fn read(&self) -> String {
        // Either way, what has arrived is there.
        let _ = self.ended.recv_timeout(STDERR_GRACE);
        String::from_utf8_lossy(&lock(&self.tail))
            .replace(|c: char| c.is_control() && c != '\n', "")
            .trim()
            .to_owned()
    }
}

/// Reads `stderr` until it ends, and keeps the last [`STDERR_TAIL_LEN`] bytes in `tail`. Dropping
/// `_reading` tells that it has ended.
fn keep_tail(mut stderr: ChildStderr, tail: &Mutex<Vec<u8>>, _reading: Sender<()>) {
    let mut buf = [0; 1024];
    while let Ok(read @ 1..) = stderr.read(&mut buf) {
        let mut tail = lock(tail);
        tail.extend_from_slice(&buf[..read]);
        let excess = tail.len().saturating_sub(STDERR_TAIL_LEN);
        tail.drain(..excess);
    }
}
