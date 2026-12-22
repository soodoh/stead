//! A real Steady in this process, on a scratch `STEAD_HOME`, driven through `stead-client`.
#![allow(dead_code, reason = "each test binary uses only some of these helpers")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection, RequestId};
use stead_daemon::database::WriteTx;
use stead_daemon::database::thread_log::{self, NewEntry};
use stead_daemon::database::threads;
use stead_daemon::paths::Paths;
use stead_daemon::serve::{self, Options, RunningSteady};
use stead_daemon::session::Requests;
use stead_protocol::codec::MAX_FRAME_LEN;
use stead_protocol::handshake::{Build, ClientKind};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::server::Principal;
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{EntryBody, Item, ItemId, ItemKind, Origin, ThreadId};
use stead_protocol::{Timestamp, Ulid};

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

    pub fn advance_clock(&self, by: Duration) {
        let millis = i64::try_from(by.as_millis()).unwrap();
        self.now.fetch_add(millis, Ordering::SeqCst);
    }

    /// How the tests' Steady runs: the tests' build and clock, and [`Say`].
    pub fn options(&self) -> Options {
        let now = Arc::clone(&self.now);
        Options {
            build: build(),
            clock: Arc::new(move || {
                Timestamp::from_unix_millis(now.load(Ordering::SeqCst)).unwrap()
            }),
            requests: Arc::new(Say::default()),
            ..Options::default()
        }
    }

    pub fn start(&self, options: Options) -> RunningSteady {
        let lock = serve::acquire(&self.paths()).unwrap();
        serve::start_in_process(&self.paths(), lock, options).unwrap()
    }

    /// A client that is connected to the Steady on this home, and the Environment id it met.
    pub fn connect(&self) -> (Client, Ulid) {
        let socket = self.paths().socket();
        let backoff = Backoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(50),
        };
        let client = Client::with_dialer(
            ClientConfig::local(build(), ClientKind::Stead),
            backoff,
            move || Connection::unix(std::os::unix::net::UnixStream::connect(&socket)?),
        );
        let ClientEvent::Connected { environment_id } = next_event(&client) else {
            panic!("the first event is the connection");
        };
        (client, environment_id)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn next_event(client: &Client) -> ClientEvent {
    client
        .events()
        .recv_timeout(Duration::from_secs(10))
        .expect("the client emits an event")
}

/// The outcome of `request`, skipping the events before it.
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
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        assert_eq!(body, RequestBody::TestIncrement);
        let last_seq = thread_log::last_seq(tx, &thread_id())?;
        if last_seq.is_none() {
            let thread = Thread {
                id: thread_id(),
                cwd: "/".to_owned(),
                title: None,
                state: ThreadState::Idle,
                profile: "claude".to_owned(),
            };
            threads::create(tx, &thread)?;
        }
        let seq = last_seq.unwrap_or(0) + 1;
        let text = if self.oversized == Some(seq) {
            "x".repeat(MAX_FRAME_LEN)
        } else {
            format!("message {seq}")
        };
        let entry = thread_log::append(tx, &thread_id(), message(seq, text, now))?;
        if self
            .failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(Outcome::Result(ResponseBody::TestIncremented {
            count: entry.seq,
        }))
    }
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
