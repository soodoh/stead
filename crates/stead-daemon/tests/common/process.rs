//! `steady` as a real process, on a scratch `STEAD_HOME`.

use std::fs;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use stead_client::{Client, ClientConfig, ClientEvent, RequestId};
use stead_daemon::build;
use stead_holder::client::{HolderClient, HolderSpawnRequest, SpawnSpec};
use stead_holder::paths::{HolderId, HolderPaths};
use stead_protocol::CloseReason;
use stead_protocol::handshake::ClientKind;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};

use super::home::files_in;
use super::{PATIENCE, end_holder, next_event, outcome};

/// `steady serve`'s documented "already running" exit code, pinned here as a contract.
pub const ALREADY_RUNNING: i32 = 75;

/// Asks for a restart into the `steady` at `path`.
pub fn request_restart(client: &Client, path: &Path) -> RequestId {
    client.request(RequestBody::SteadyRestart {
        path: path.to_str().unwrap().to_owned(),
    })
}

/// The outcome of asking for a restart into the `steady` at `path`.
pub fn restart(client: &Client, path: &Path) -> Outcome {
    outcome(client, request_restart(client, path))
}

pub fn restarted() -> Outcome {
    Outcome::Result(ResponseBody::SteadyRestarted)
}

/// Waits for `ClientEvent::Closed { reason: expected }` followed by `ClientEvent::Disconnected`.
pub fn wait_for_closed_then_disconnected(client: &Client, expected: CloseReason) {
    let deadline = Instant::now() + PATIENCE;
    let mut saw_closed = false;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let event = client
            .events()
            .recv_timeout(left)
            .unwrap_or_else(|_| panic!("timed out waiting for Closed({expected:?})/Disconnected"));
        match event {
            ClientEvent::Closed { reason } => {
                assert_eq!(reason, expected);
                saw_closed = true;
            }
            ClientEvent::Disconnected => {
                assert!(
                    saw_closed,
                    "expected ClientEvent::Closed({expected:?}) before Disconnected"
                );
                return;
            }
            _ => {}
        }
    }
}

/// A scratch directory with a `STEAD_HOME` and separate XDG directories, which a correctly
/// isolated Steady never touches. It ends any Steady it started when dropped.
pub struct Scratch {
    pub root: PathBuf,
    pub serve: Option<Child>,
    pub detached: Option<i32>,
}

impl Scratch {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Short, so the socket path stays under the platform's limit.
        let root = std::env::temp_dir().join(format!(
            "sd-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        let scratch = Self {
            root,
            serve: None,
            detached: None,
        };
        fs::create_dir_all(scratch.bin()).unwrap();
        scratch
    }

    pub fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    /// Writes `steady.toml` inside this scratch `STEAD_HOME`.
    pub fn configure(&self, config: &str) {
        let dir = self.home().join("config");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("steady.toml"), config).unwrap();
    }

    /// Spawns a detached orphan holder running `program` with `args` inside this scratch home.
    pub fn spawn_orphan_holder(&self, id: &str, program: &Path, args: &[&str]) -> PathBuf {
        let holder_id = HolderId::new(id).unwrap();
        let paths = HolderPaths::from_dirs(&self.home(), &self.home().join("state"), &holder_id);
        fs::create_dir_all(paths.socket.parent().unwrap()).unwrap();
        fs::create_dir_all(paths.spool.parent().unwrap()).unwrap();
        let mut spawn = SpawnSpec::new(program, &self.root);
        spawn.args = args.iter().map(|arg| (*arg).to_owned()).collect();
        let request = HolderSpawnRequest::new(
            env!("CARGO_BIN_EXE_steady"),
            holder_id,
            paths.clone(),
            spawn,
        );
        let (client, _spawned) = HolderClient::spawn(&request).expect("spawn orphan holder");
        client.close();
        paths.socket
    }

    /// Where Steady looks for `claude` first. It is empty unless a test puts one there.
    pub fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }

    pub fn socket(&self) -> PathBuf {
        self.home().join("steady.sock")
    }

    pub fn log(&self) -> PathBuf {
        self.home().join("state/steady.log")
    }

    pub fn steady(&self, args: &[&str]) -> Command {
        let path = std::env::var("PATH").unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_steady"));
        command
            .args(args)
            .env("STEAD_HOME", self.home())
            .env("PATH", format!("{}:{path}", self.bin().display()))
            .env("HOME", self.root.join("user"))
            .env("XDG_RUNTIME_DIR", self.root.join("xdg-runtime"))
            // No test shows anything on the desktop it runs on.
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("XDG_DATA_HOME", self.root.join("xdg-data"))
            .env("XDG_STATE_HOME", self.root.join("xdg-state"))
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config"))
            .env("TMPDIR", self.root.join("tmp"));
        command
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.steady(args).output().expect("run steady")
    }

    /// Starts `steady serve` in the foreground and waits for its socket to accept.
    pub fn serve(&mut self) {
        let child = self
            .steady(&["serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn steady serve");
        self.serve = Some(child);
        self.wait_until_accepting();
    }

    pub fn wait_until_accepting(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        while Instant::now() < deadline {
            if UnixStream::connect(self.socket()).is_ok() {
                return;
            }
            if let Some(child) = &mut self.serve
                && let Some(status) = child.try_wait().unwrap()
            {
                let mut stderr = String::new();
                child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut stderr)
                    .unwrap();
                panic!("steady serve exited with {status}: {stderr}");
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("steady never accepted on {}", self.socket().display());
    }

    /// The pid of the Steady that [`serve`](Self::serve) started.
    pub fn pid(&self) -> i32 {
        self.serve.as_ref().unwrap().id().try_into().unwrap()
    }

    /// Kills the Steady that [`serve`](Self::serve) started, as a crash would.
    pub fn kill(&mut self) {
        let mut steady = self.serve.take().unwrap();
        steady.kill().unwrap();
        steady.wait().unwrap();
    }

    /// A copy of the `steady` under test, at another path.
    pub fn copy_steady(&self) -> PathBuf {
        let copy = self.root.join("steady-copy");
        // By another process, so that this one never has the binary open for writing.
        let copied = Command::new("cp")
            .arg(env!("CARGO_BIN_EXE_steady"))
            .arg(&copy)
            .status()
            .unwrap();
        assert!(copied.success());
        copy
    }

    /// The sockets of the holders on this home.
    pub fn holder_sockets(&self) -> Vec<PathBuf> {
        files_in(&self.home().join("h"))
    }

    /// A client of this test's build that is connected to the Steady.
    pub fn connect(&self) -> Client {
        let client = Client::connect_unix(
            ClientConfig::local(build::current(), ClientKind::Stead),
            self.socket(),
        );
        let connected = next_event(&client);
        assert!(
            matches!(connected, ClientEvent::Connected { .. }),
            "{connected:?}"
        );
        client
    }

    /// Every JSON line in Steady's log.
    pub fn log_lines(&self) -> Vec<Value> {
        fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("each log line is JSON"))
            .collect()
    }

    /// The pids the log says each Steady started with.
    pub fn logged_pids(&self) -> Vec<i32> {
        self.log_lines()
            .iter()
            .filter(|line| line["fields"]["message"] == "steady starting")
            .map(|line| line["fields"]["pid"].as_i64().unwrap() as i32)
            .collect()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(mut child) = self.serve.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(pid) = self.detached.take() {
            // SAFETY: plain kill(2) of the Steady this test started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        for socket in self.holder_sockets() {
            let _ = end_holder(&socket);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}
