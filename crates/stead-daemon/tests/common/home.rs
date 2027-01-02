//! A scratch `STEAD_HOME`, and running and connecting to a Steady on it.

use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection};
use stead_daemon::notifications::sink;
use stead_daemon::paths::Paths;
use stead_daemon::profile::Variables;
use stead_daemon::serve::{self, Options, RunningSteady};
use stead_holder::client::HolderClient;
use stead_holder::protocol::{HolderMessage, Signal};
use stead_holder::spool::Record;
use stead_protocol::handshake::{Build, ClientKind};
use stead_protocol::{Timestamp, Ulid};

use super::say::Say;
use super::script::write_script;
use super::wait::{PATIENCE, next_event, wait_for};

/// Disables automatic Turn 1 title generation for subprocess (`Scratch`) tests that don't
/// exercise titling. In-process tests get `auto_titles: false` from [`Home::options`].
pub const NO_AUTO_TITLES: &str = "[titles]\nauto = false\nrefine = \"off\"\n";

/// 2023-11-14T22:13:20Z, where every test's clock starts.
pub(super) const START_MILLIS: i64 = 1_700_000_000_000;

pub fn build() -> Build {
    Build {
        version: "0.1.0".to_owned(),
        git_sha: "64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be".to_owned(),
    }
}

/// A scratch `STEAD_HOME`, and the clock every Steady on it reads.
pub struct Home {
    root: PathBuf,
    now: Arc<AtomicI64>,
}

impl Home {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Short, so the socket path stays under the platform's limit.
        let root = std::env::temp_dir().join(format!(
            "ss-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self {
            root,
            now: Arc::new(AtomicI64::new(START_MILLIS)),
        }
    }

    pub fn paths(&self) -> Paths {
        Paths::resolve(
            |name| (name == "STEAD_HOME").then(|| self.root.clone().into()),
            0,
            Path::new("/"),
        )
        .unwrap()
    }

    /// Makes `text` the `steady.toml`, in one step.
    pub fn configure(&self, text: &str) {
        let config = self.paths().config;
        fs::create_dir_all(&config).unwrap();
        let unfinished = config.join("unfinished");
        fs::write(&unfinished, text).unwrap();
        fs::rename(unfinished, config.join("steady.toml")).unwrap();
    }

    pub fn now(&self) -> Timestamp {
        Timestamp::from_unix_millis(self.now.load(Ordering::SeqCst)).unwrap()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn advance_clock(&self, by: Duration) {
        let millis = i64::try_from(by.as_millis()).unwrap();
        self.now.fetch_add(millis, Ordering::SeqCst);
    }

    /// The program Steady runs as `claude`. A test that wants one [installs](Self::install)
    /// it, so no test ever runs the real one.
    pub fn claude(&self) -> PathBuf {
        self.root.join("claude")
    }

    /// Makes `script`, for `sh`, the program Steady runs as `claude`.
    pub fn install(&self, script: &str) {
        write_script(&self.claude(), script);
    }

    /// The directory holding the holder sockets on this home.
    pub(super) fn holder_sockets_dir(&self) -> PathBuf {
        self.root.join("h")
    }

    /// The directory holding the holder spools on this home.
    pub(super) fn spools_dir(&self) -> PathBuf {
        self.root.join("state/holders")
    }

    /// The sockets of the holders on this home.
    pub fn holder_sockets(&self) -> Vec<PathBuf> {
        files_in(&self.holder_sockets_dir())
    }

    /// The spools of the holders on this home.
    pub fn spools(&self) -> Vec<PathBuf> {
        files_in(&self.spools_dir())
    }

    /// The environment that the tests' Steady finds Harnesses in. Only what a test
    /// [installs](write_script) in the home is on its PATH, so no test runs a real Harness.
    pub fn variables(&self) -> Variables {
        let root = self.root.clone();
        Arc::new(move |name| match name {
            "PATH" => Some(root.clone().into()),
            "HOME" => Some(root.join("user").into()),
            _ => None,
        })
    }

    /// How the tests' Steady runs: the tests' build and clock, [`Say`], real holders for
    /// whatever is installed as `claude`, and automatic titles off so background one-shots never
    /// race unrelated suites (titling tests opt back in with `auto_titles: true`).
    pub fn options(&self) -> Options {
        let now = Arc::clone(&self.now);
        Options {
            build: build(),
            clock: Arc::new(move || {
                Timestamp::from_unix_millis(now.load(Ordering::SeqCst)).unwrap()
            }),
            requests: Arc::new(Say::default()),
            steady_binary: env!("CARGO_BIN_EXE_steady").into(),
            variables: self.variables(),
            auto_titles: false,
            notification_sinks: sink::none(),
            ..Options::default()
        }
    }

    pub fn start(&self, options: Options) -> RunningSteady {
        // A process that another test is starting holds on to every open file for a moment,
        // a stopped Steady's lock among them.
        let lock = wait_for("the lock", || serve::acquire(&self.paths()).ok());
        serve::start_in_process(&self.paths(), lock, options).unwrap()
    }

    /// A client that is connected to the Steady on this home, and the Environment id it met.
    #[track_caller]
    pub fn connect(&self) -> (Client, Ulid) {
        self.connect_while(Arc::new(AtomicBool::new(true)))
    }

    /// Like [`connect`](Self::connect), but once the client has lost the connection, it finds
    /// Steady again only while `online` is set.
    #[track_caller]
    pub fn connect_while(&self, online: Arc<AtomicBool>) -> (Client, Ulid) {
        let socket = self.paths().socket();
        let backoff = Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(50),
        };
        let client = Client::with_dialer(
            ClientConfig::local(build(), ClientKind::Stead),
            backoff,
            move || {
                if !online.load(Ordering::SeqCst) {
                    return Err(io::ErrorKind::NetworkUnreachable.into());
                }
                Connection::unix(UnixStream::connect(&socket)?)
            },
        );
        let ClientEvent::Connected { environment_id } = next_event(&client) else {
            panic!("the first event is the connection");
        };
        (client, environment_id)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        // Holders outlive Steady, so nothing else ends them.
        for socket in self.holder_sockets() {
            let _ = end_holder(&socket);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(super) fn files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries.map(|entry| entry.unwrap().path()).collect()
}

/// Kills a holder's child and acknowledges its exit, and returns once that has ended the
/// holder.
pub fn end_holder(socket: &Path) -> Option<()> {
    let mut holder = HolderClient::connect(socket).ok()?;
    holder.signal(Signal::Kill).ok()?;
    holder.read_from(0).ok()?;
    // The holder closes the connection once its spool is gone.
    while let Some(message) = holder.next_message_timeout(PATIENCE).ok()? {
        match message {
            HolderMessage::Record(record) if matches!(record.record, Record::Exit { .. }) => {
                holder.acknowledge(record.seq).ok()?;
            }
            HolderMessage::CursorOutOfRange { acknowledged, .. } => {
                holder.read_from(acknowledged).ok()?;
            }
            _ => {}
        }
    }
    Some(())
}
