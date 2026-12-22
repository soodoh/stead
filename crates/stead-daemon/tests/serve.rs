//! `steady serve`, `steady start` and `steady --build` as real processes, each on its own
//! `STEAD_HOME`.

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use stead_client::{Client, ClientConfig, ClientEvent};
use stead_daemon::build;
use stead_protocol::handshake::ClientKind;

/// `steady serve`'s documented "already running" exit code, pinned here as a contract.
const ALREADY_RUNNING: i32 = 75;

/// A scratch directory with a `STEAD_HOME` and separate XDG directories, which a correctly
/// isolated Steady never touches. It ends any Steady it started when dropped.
struct Scratch {
    root: PathBuf,
    serve: Option<Child>,
    detached: Option<i32>,
}

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Short, so the socket path stays under the platform's limit.
        let root = std::env::temp_dir().join(format!(
            "sd-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self {
            root,
            serve: None,
            detached: None,
        }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn socket(&self) -> PathBuf {
        self.home().join("steady.sock")
    }

    fn log(&self) -> PathBuf {
        self.home().join("state/steady.log")
    }

    fn steady(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_steady"));
        command
            .args(args)
            .env("STEAD_HOME", self.home())
            .env("HOME", self.root.join("user"))
            .env("XDG_RUNTIME_DIR", self.root.join("xdg-runtime"))
            .env("XDG_DATA_HOME", self.root.join("xdg-data"))
            .env("XDG_STATE_HOME", self.root.join("xdg-state"))
            .env("XDG_CONFIG_HOME", self.root.join("xdg-config"))
            .env("TMPDIR", self.root.join("tmp"));
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.steady(args).output().expect("run steady")
    }

    /// Starts `steady serve` in the foreground and waits for its socket to accept.
    fn serve(&mut self) {
        let child = self
            .steady(&["serve"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn steady serve");
        self.serve = Some(child);
        self.wait_until_accepting();
    }

    fn wait_until_accepting(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(10);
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

    /// Every JSON line in Steady's log.
    fn log_lines(&self) -> Vec<Value> {
        fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("each log line is JSON"))
            .collect()
    }

    /// The pids the log says each Steady started with.
    fn logged_pids(&self) -> Vec<i32> {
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
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn next_event(client: &Client) -> ClientEvent {
    client
        .events()
        .recv_timeout(Duration::from_secs(10))
        .expect("the client emits an event")
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    match fs::read_dir(dir) {
        Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn stead_home_isolates_every_directory() {
    let mut scratch = Scratch::new();
    scratch.serve();
    let home = scratch.home();
    assert_eq!(
        fs::metadata(&home).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(home.join("steady.lock").is_file());
    assert!(home.join("data/steady.db").is_file());
    assert!(scratch.log().is_file());
    for outside in [
        "user",
        "xdg-runtime",
        "xdg-data",
        "xdg-state",
        "xdg-config",
        "tmp",
    ] {
        assert_eq!(
            entries(&scratch.root.join(outside)),
            Vec::<PathBuf>::new(),
            "{outside}"
        );
    }
}

#[test]
fn the_recovery_phases_are_logged_in_order_as_json() {
    let mut scratch = Scratch::new();
    scratch.serve();
    let phases: Vec<String> = scratch
        .log_lines()
        .iter()
        .filter(|line| line["fields"]["message"] == "recovery phase")
        .map(|line| line["fields"]["phase"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        phases,
        ["database", "settings", "holders", "resume", "accept"]
    );
}

#[test]
fn a_second_serve_exits_with_the_already_running_code() {
    let mut scratch = Scratch::new();
    scratch.serve();
    let second = scratch.run(&["serve"]);
    assert_eq!(second.status.code(), Some(ALREADY_RUNNING));
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("already running"),
        "{second:?}"
    );
    // The first is still serving.
    UnixStream::connect(scratch.socket()).unwrap();
}

#[test]
fn a_client_of_the_same_build_connects_and_meets_the_same_environment_after_a_kill() {
    let mut scratch = Scratch::new();
    scratch.serve();
    let client = Client::connect_unix(
        ClientConfig::local(build::current(), ClientKind::Stead),
        scratch.socket(),
    );
    let connected = next_event(&client);
    assert!(
        matches!(connected, ClientEvent::Connected { .. }),
        "{connected:?}"
    );

    let mut steady = scratch.serve.take().unwrap();
    steady.kill().unwrap();
    steady.wait().unwrap();
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    scratch.serve();
    assert_eq!(next_event(&client), connected);
}

#[test]
fn start_detaches_a_steady_and_is_idempotent() {
    let mut scratch = Scratch::new();
    let first = scratch.run(&["start"]);
    let pids = scratch.logged_pids();
    scratch.detached = pids.first().copied();
    assert!(first.status.success(), "{first:?}");
    UnixStream::connect(scratch.socket()).expect("steady start returns once it accepts");
    assert_eq!(pids.len(), 1);

    // Detached: a session of its own, so no terminal or session leader of ours ends it,
    // and, forked again after `setsid`, not that session's leader, so it can never
    // acquire a controlling terminal.
    // SAFETY: getsid(2) has no memory effects.
    let (ours, theirs) = unsafe { (libc::getsid(0), libc::getsid(pids[0])) };
    assert_ne!(theirs, -1);
    assert_ne!(ours, theirs);
    assert_ne!(
        theirs, pids[0],
        "the detached Steady is not a session leader"
    );

    let second = scratch.run(&["start"]);
    assert!(second.status.success(), "{second:?}");
    assert!(String::from_utf8_lossy(&second.stderr).contains("already running"));
    assert_eq!(scratch.logged_pids(), pids, "no second Steady started");
}

#[test]
fn start_with_a_relative_stead_home_serves_where_it_resolves_from_the_caller() {
    let mut scratch = Scratch::new();
    let output = scratch
        .steady(&["start"])
        .env("STEAD_HOME", "home")
        .current_dir(&scratch.root)
        .output()
        .unwrap();
    scratch.detached = scratch.logged_pids().first().copied();
    assert!(output.status.success(), "{output:?}");
    UnixStream::connect(scratch.socket()).expect("Steady serves under the caller's ./home");
}

#[test]
fn concurrent_starts_all_succeed_with_one_steady() {
    let mut scratch = Scratch::new();
    let starts: Vec<Child> = (0..3)
        .map(|_| {
            scratch
                .steady(&["start"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    let statuses: Vec<_> = starts
        .into_iter()
        .map(|child| child.wait_with_output().unwrap().status)
        .collect();
    scratch.detached = scratch.logged_pids().first().copied();
    assert!(
        statuses.iter().all(|status| status.success()),
        "{statuses:?}"
    );
    assert_eq!(scratch.logged_pids().len(), 1);
}

// Tests always build in a git checkout, so the commit is known.
#[test]
fn build_prints_the_version_and_commit_as_json() {
    let scratch = Scratch::new();
    let output = scratch.run(&["--build"]);
    assert!(output.status.success());
    let build: Value = serde_json::from_slice(&output.stdout).expect("--build prints JSON");
    assert_eq!(build["version"], env!("CARGO_PKG_VERSION"));
    let sha = build["git_sha"].as_str().unwrap();
    assert_eq!(sha.len(), 40, "{sha}");
    assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()), "{sha}");
    assert_eq!(build.as_object().unwrap().len(), 2);
}
