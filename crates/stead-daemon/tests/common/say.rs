//! The Thread the tests write to, and [`Say`], which adds a message to it.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use stead_client::Client;
use stead_daemon::database::WriteTx;
use stead_daemon::database::thread_log::{self, NewEntry};
use stead_daemon::database::threads;
use stead_daemon::profile::Profiles;
use stead_daemon::session::Requests;
use stead_protocol::Timestamp;
use stead_protocol::codec::MAX_FRAME_LEN;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::server::Principal;
use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
use stead_protocol::thread_log::{EntryBody, Item, ItemId, ItemKind, Origin, ThreadId};

use super::home::START_MILLIS;
use super::wait::outcome;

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
