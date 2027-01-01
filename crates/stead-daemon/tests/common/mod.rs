//! A real Steady in this process, on a scratch `STEAD_HOME`, driven through `stead-client`.
#![allow(dead_code, reason = "each test binary uses only some of these helpers")]

pub mod claude;
pub mod pi;
pub mod process;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection, RequestId};
use stead_daemon::database::WriteTx;
use stead_daemon::database::thread_log::{self, NewEntry};
use stead_daemon::database::threads;
use stead_daemon::notifications::sink;
use stead_daemon::paths::Paths;
use stead_daemon::profile::{Profiles, Variables};
use stead_daemon::serve::{self, Options, RunningSteady};
use stead_daemon::session::Requests;
use stead_holder::client::HolderClient;
use stead_holder::protocol::{HolderMessage, Signal};
use stead_holder::spool::Record;
use stead_protocol::codec::MAX_FRAME_LEN;
use stead_protocol::environment_index::IndexChange;
use stead_protocol::handshake::{Build, ClientKind};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::server::Principal;
use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
use stead_protocol::thread_log::{EntryBody, Item, ItemId, ItemKind, Origin, ThreadId};
use stead_protocol::{Timestamp, Ulid};

/// Disables automatic Turn 1 title generation for subprocess (`Scratch`) tests that don't
/// exercise titling. In-process tests get `auto_titles: false` from [`Home::options`].
pub const NO_AUTO_TITLES: &str = "[titles]\nauto = false\nrefine = \"off\"\n";

/// 2023-11-14T22:13:20Z, where every test's clock starts.
const START_MILLIS: i64 = 1_700_000_000_000;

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
    fn holder_sockets_dir(&self) -> PathBuf {
        self.root.join("h")
    }

    /// The directory holding the holder spools on this home.
    fn spools_dir(&self) -> PathBuf {
        self.root.join("state/holders")
    }

    /// The sockets of the holders on this home.
    pub fn holder_sockets(&self) -> Vec<PathBuf> {
        files_in(&self.holder_sockets_dir())
    }

    /// Waits until no Harness runs on this home.
    #[track_caller]
    pub fn wait_for_no_process(&self) {
        self.wait_for_no_process_inner(None, String::new);
    }

    /// Waits until no Harness runs on this home, reporting `context`, remaining holder sockets
    /// and spools, and `details` if the wait times out.
    #[track_caller]
    pub fn wait_for_no_process_with(&self, context: &str, details: impl FnOnce() -> String) {
        self.wait_for_no_process_inner(Some(context), details);
    }

    #[track_caller]
    fn wait_for_no_process_inner(&self, context: Option<&str>, details: impl FnOnce() -> String) {
        let start = Instant::now();
        wait_for_or(
            || self.holder_sockets().is_empty().then_some(()),
            || self.no_process_timeout_message(context, start.elapsed(), &details()),
        );
    }

    fn no_process_timeout_message(
        &self,
        context: Option<&str>,
        elapsed: Duration,
        details: &str,
    ) -> String {
        let mut out =
            format!("the end of the process never came (elapsed={elapsed:?}, timeout={PATIENCE:?}");
        if let Some(context) = context {
            let _ = write!(out, ", context={context}");
        }
        let _ = writeln!(out, ")");
        write_diagnostic_dir(
            &mut out,
            "holder sockets",
            &self.holder_sockets_dir(),
            self.holder_sockets(),
            describe_socket,
        );
        write_diagnostic_dir(
            &mut out,
            "holder spools",
            &self.spools_dir(),
            self.spools(),
            describe_spool,
        );
        if !details.is_empty() {
            let _ = write!(out, "{details}");
            if !details.ends_with('\n') {
                out.push('\n');
            }
        }
        out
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

/// Makes `script`, for `sh`, a program at `path`.
pub fn write_script(path: &Path, script: &str) {
    fs::write(path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Pure POSIX `sh` snippet that appends one newline-flattened launch line (`prefix` + args) to
/// `target`, so multi-line arguments such as `--append-system-prompt` stay on a single line.
pub fn sh_log_launch(prefix: &str, target: &str) -> String {
    format!(
        r#"_nl="
"
_s="{prefix}"
for _a in "$@"; do
    while :; do
        case "$_a" in
            *"$_nl"*) _a="${{_a%%"$_nl"*}} ${{_a#*"$_nl"}}" ;;
            *) break ;;
        esac
    done
    _s="${{_s:+$_s }}$_a"
done
printf '%s\n' "$_s" >> "{target}""#
    )
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries.map(|entry| entry.unwrap().path()).collect()
}

fn write_diagnostic_dir(
    out: &mut String,
    label: &str,
    dir: &Path,
    mut entries: Vec<PathBuf>,
    describe: impl Fn(&Path) -> String,
) {
    entries.sort();
    let _ = write!(out, "  {label} {}:", dir.display());
    if entries.is_empty() {
        let _ = writeln!(out, " []");
        return;
    }
    let _ = writeln!(out);
    for entry in &entries {
        let _ = writeln!(out, "    {}", describe(entry));
    }
}

fn describe_socket(path: &Path) -> String {
    let probe = match UnixStream::connect(path) {
        Ok(_) => "accepting".to_owned(),
        Err(err) => format!("connect_err={:?}", err.kind()),
    };
    format!("{} ({probe})", path.display())
}

fn describe_spool(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(meta) => format!("{} ({} bytes)", path.display(), meta.len()),
        Err(err) => format!("{} (metadata_err={:?})", path.display(), err.kind()),
    }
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

/// How long a test waits for something that should happen soon.
///
/// It is long because the machine that runs the tests may be busy with other test suites, and a
/// test that passes takes no longer for it. It stays below the fake harness's 30 s waits and
/// nextest's 120 s limit, so that a stuck wait fails with its own message.
pub const PATIENCE: Duration = Duration::from_secs(25);

/// Waits until `look` finds something. `what` names it when it never does.
pub fn wait_for<T>(what: &str, look: impl FnMut() -> Option<T>) -> T {
    wait_for_or(look, || format!("{what} never came"))
}

/// Like [`wait_for`], but `failure` says what went wrong, from what is there by then.
#[track_caller]
pub fn wait_for_or<T>(mut look: impl FnMut() -> Option<T>, failure: impl FnOnce() -> String) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(found) = look() {
            return found;
        }
        if Instant::now() >= deadline {
            panic!("{}", failure());
        }
        thread::sleep(Duration::from_millis(5));
    }
}

#[track_caller]
pub fn next_event(client: &Client) -> ClientEvent {
    client
        .events()
        .recv_timeout(PATIENCE)
        .expect("the client emits an event")
}

/// The kind of the record that `change` is to.
pub fn kind_of(change: &IndexChange) -> &str {
    match change {
        IndexChange::Upsert { record } => &record.kind,
        IndexChange::Delete { kind, .. } => kind,
    }
}

/// The outcome of `request`, skipping the events before it.
#[track_caller]
pub fn outcome(client: &Client, request: RequestId) -> Outcome {
    loop {
        if let ClientEvent::Response {
            request_id,
            outcome,
        } = next_event(client)
            && request_id == request
        {
            return outcome;
        }
    }
}

/// The Thread that [`Say`] writes to.
pub fn thread_id() -> ThreadId {
    ThreadId::new("01HF7YAT00TESTTHREAD000000")
}

/// Creates the Thread that [`thread_id`] names.
pub fn create_thread(tx: &mut WriteTx<'_>) -> rusqlite::Result<()> {
    let thread = Thread {
        id: thread_id(),
        project_id: None,
        cwd: "/".to_owned(),
        title: None,
        state: ThreadState::Idle,
        profile: "claude".to_owned(),
        model: None,
        effort: None,
        model_options: BTreeMap::new(),
        access_level: AccessLevel::FullAccess,
        plan_mode: false,
        parent: None,
    };
    threads::create(
        tx,
        &thread,
        Timestamp::from_unix_millis(START_MILLIS).unwrap(),
    )
}

/// Answers `test_increment`, instead of the requests Steady answers, by adding the user
/// message "message <seq>" to a Thread's log and returning its seq. It creates the Thread
/// for the first message.
#[derive(Default)]
pub struct Say {
    /// How many times to fail, as a broken database would, after adding the message.
    pub failures: AtomicUsize,
    /// The seq of a message to make too long for one frame.
    pub oversized: Option<u64>,
}

impl Requests for Say {
    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        _: Principal,
        body: RequestBody,
        _: &Profiles,
        _: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        assert_eq!(body, RequestBody::TestIncrement);
        let last_seq = thread_log::last_seq(tx, &thread_id())?;
        if last_seq.is_none() {
            create_thread(tx)?;
        }
        let seq = last_seq.unwrap_or(0) + 1;
        let text = if self.oversized == Some(seq) {
            "x".repeat(MAX_FRAME_LEN)
        } else {
            format!("message {seq}")
        };
        let entry = thread_log::append(tx, &thread_id(), message(seq, text, now))?;
        if take_one(&self.failures) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(Outcome::Result(ResponseBody::TestIncremented {
            count: entry.seq,
        }))
    }
}

/// Counts `left` down by one, and returns whether there was one left.
pub fn take_one(left: &AtomicUsize) -> bool {
    left.try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
        left.checked_sub(1)
    })
    .is_ok()
}

fn message(seq: u64, text: String, now: Timestamp) -> NewEntry {
    NewEntry {
        timestamp: now,
        turn_id: None,
        body: EntryBody::Create {
            item: Item {
                id: ItemId::new(format!("item-{seq}")),
                turn_id: None,
                scope: None,
                session_index: 0,
                anchor: None,
                origin: Origin::Live,
                rewound_by: None,
                resolution: None,
                kind: ItemKind::UserMessage {
                    text,
                    attachments: Vec::new(),
                    withdrawn: false,
                    sender: None,
                },
            },
        },
    }
}

/// Has the Steady behind `client` add a message to the Thread, and returns its seq.
pub fn say(client: &Client) -> u64 {
    let request = client.request(RequestBody::TestIncrement);
    said(outcome(client, request))
}

pub fn said(outcome: Outcome) -> u64 {
    let Outcome::Result(ResponseBody::TestIncremented { count }) = outcome else {
        panic!("the message wasn't added: {outcome:?}");
    };
    count
}
