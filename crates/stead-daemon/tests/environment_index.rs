//! The Environment index of a real Steady, followed through `stead-client`: its snapshot, its
//! live changes, resuming, and the 7 days for which that works.

mod common;

use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Home, next_event, outcome, said, take_one};
use serde_json::{Value, json};
use stead_client::{Client, ClientEvent};
use stead_daemon::database::WriteTx;
use stead_daemon::database::environment_index::{self, RecordTooLarge};
use stead_daemon::profile::Profiles;
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::Requests;
use stead_protocol::Timestamp;
use stead_protocol::environment_index::{IndexChange, IndexRecord, IndexRecords, MAX_RECORD_LEN};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::server::Principal;
use stead_protocol::stream::{Cursor, SubscriptionId};

/// Answers `test_increment`, instead of the requests Steady answers, by making the changes it
/// was last [given](Self::publish), all in the request's transaction.
#[derive(Clone, Default)]
struct Publisher {
    changes: Arc<Mutex<Vec<IndexChange>>>,
    /// How many times to fail, as a broken database would, after making the changes.
    failures: Arc<AtomicUsize>,
}

impl Publisher {
    /// How a Steady runs that this publishes to.
    fn options(&self, home: &Home) -> Options {
        Options {
            requests: Arc::new(self.clone()),
            ..home.options()
        }
    }

    /// Has the Steady behind `client` make `changes`.
    #[track_caller]
    fn publish(&self, client: &Client, changes: impl IntoIterator<Item = IndexChange>) {
        assert_eq!(self.publish_counting_refused(client, changes), 0);
    }

    /// Like [`publish`](Self::publish), but returns how many of `changes` were refused.
    fn publish_counting_refused(
        &self,
        client: &Client,
        changes: impl IntoIterator<Item = IndexChange>,
    ) -> u64 {
        *self.changes.lock().unwrap() = changes.into_iter().collect();
        said(outcome(client, client.request(RequestBody::TestIncrement)))
    }
}

impl Requests for Publisher {
    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        _: Principal,
        _: RequestBody,
        _: &Profiles,
        _: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let mut refused = 0;
        for change in self.changes.lock().unwrap().iter() {
            match change {
                IndexChange::Upsert { record } => {
                    let upserted = environment_index::upsert(tx, record, now)?;
                    refused += u64::from(upserted == Err(RecordTooLarge));
                }
                IndexChange::Delete { kind, key } => {
                    environment_index::delete(tx, kind, key, now)?;
                }
            }
        }
        if take_one(&self.failures) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(Outcome::Result(ResponseBody::TestIncremented {
            count: refused,
        }))
    }
}

fn record(kind: &str, key: &str, value: Value) -> IndexRecord {
    IndexRecord {
        kind: kind.to_owned(),
        key: key.to_owned(),
        value,
    }
}

fn upsert(kind: &str, key: &str, value: Value) -> IndexChange {
    IndexChange::Upsert {
        record: record(kind, key, value),
    }
}

fn delete(kind: &str, key: &str) -> IndexChange {
    IndexChange::Delete {
        kind: kind.to_owned(),
        key: key.to_owned(),
    }
}

/// Subscribes to the index, and waits for the snapshot.
fn subscribe(client: &Client) -> (SubscriptionId, Cursor, IndexRecords) {
    let subscription_id = client.subscribe_environment_index();
    assert_eq!(
        next_event(client),
        ClientEvent::Subscribed { subscription_id }
    );
    let (cursor, records) = next_snapshot(client);
    (subscription_id, cursor, records)
}

/// The snapshot that is the next event `client` gets.
#[track_caller]
fn next_snapshot(client: &Client) -> (Cursor, IndexRecords) {
    match next_event(client) {
        ClientEvent::EnvironmentIndexSnapshot {
            cursor, records, ..
        } => (cursor, records),
        other => panic!("not a snapshot: {other:?}"),
    }
}

/// The change that is the next event `client` gets, and its cursor.
#[track_caller]
fn next_change(client: &Client) -> (Cursor, IndexChange) {
    match next_event(client) {
        ClientEvent::EnvironmentIndexChange { cursor, change, .. } => (cursor, change),
        other => panic!("not a change: {other:?}"),
    }
}

#[test]
fn a_subscription_starts_with_a_snapshot_then_gets_live_upserts_and_deletes() {
    let home = Home::new();
    let publisher = Publisher::default();
    let _steady = home.start(publisher.options(&home));
    let (writer, _) = home.connect();

    let (early, _) = home.connect();
    let (_, start, records) = subscribe(&early);
    assert_eq!((start.seq, records), (0, IndexRecords::new()));

    let before = [
        upsert("test_thread", "a", json!({ "title": "A" })),
        upsert("test_project", "a", json!({ "name": "stead" })),
    ];
    publisher.publish(&writer, before.clone());
    let (late, _) = home.connect();
    let (subscription_id, cursor, records) = subscribe(&late);
    // Its epoch is the one the index had while it was empty.
    assert_eq!(cursor, Cursor { seq: 2, ..start });
    let expected = IndexRecords::from_iter([
        record("test_project", "a", json!({ "name": "stead" })),
        record("test_thread", "a", json!({ "title": "A" })),
    ]);
    assert_eq!(records, expected);

    let live = [
        upsert("test_thread", "a", json!({ "title": "B" })),
        delete("test_project", "a"),
    ];
    for change in &live {
        publisher.publish(&writer, [change.clone()]);
    }
    for (seq, change) in (3..).zip(&live) {
        assert_eq!(
            next_change(&late),
            (Cursor { seq, ..start }, change.clone())
        );
    }
    for (seq, change) in (1..).zip(before.iter().chain(&live)) {
        assert_eq!(
            next_change(&early),
            (Cursor { seq, ..start }, change.clone())
        );
    }
    let (_, records) = late.environment_index(subscription_id).unwrap();
    let expected = IndexRecords::from_iter([record("test_thread", "a", json!({ "title": "B" }))]);
    assert_eq!(records, expected);
}

/// 7 days, for which a client can resume from a change it missed.
const WEEK: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// A client that subscribed to the index when it held one record, `test_thread` `first`, and
/// lost its connection right after.
struct Away {
    client: Client,
    online: Arc<AtomicBool>,
    subscription_id: SubscriptionId,
    /// The cursor it resumes from.
    cursor: Cursor,
}

impl Away {
    /// Returns it with the next Steady on `home`, which it stays away from.
    fn leave(home: &Home, publisher: &Publisher) -> (Self, RunningSteady) {
        let steady = home.start(publisher.options(home));
        let (writer, _) = home.connect();
        publisher.publish(&writer, [upsert("test_thread", "first", json!(1))]);
        let online = Arc::new(AtomicBool::new(true));
        let (client, _) = home.connect_while(Arc::clone(&online));
        let (subscription_id, cursor, _) = subscribe(&client);
        online.store(false, Ordering::SeqCst);
        drop(writer);
        drop(steady);
        assert_eq!(next_event(&client), ClientEvent::Disconnected);
        let away = Self {
            client,
            online,
            subscription_id,
            cursor,
        };
        (away, home.start(publisher.options(home)))
    }

    /// Connects it again. What it gets from its subscription comes next.
    fn return_home(&self) {
        self.online.store(true, Ordering::SeqCst);
        assert!(matches!(
            next_event(&self.client),
            ClientEvent::Connected { .. }
        ));
        let subscription_id = self.subscription_id;
        assert_eq!(
            next_event(&self.client),
            ClientEvent::Subscribed { subscription_id }
        );
    }

    /// The cursor of the change `seq`, in the epoch it subscribed in.
    fn at(&self, seq: u64) -> Cursor {
        Cursor { seq, ..self.cursor }
    }
}

#[test]
fn a_returning_client_gets_every_change_it_missed_and_no_snapshot() {
    let home = Home::new();
    let publisher = Publisher::default();
    let (away, _steady) = Away::leave(&home, &publisher);
    let (writer, _) = home.connect();
    // More than the session reads at a time.
    let mut missed: Vec<IndexChange> = (0..600)
        .map(|n| upsert("test_thread", &format!("{n:03}"), json!(n)))
        .collect();
    missed.push(delete("test_thread", "first"));
    publisher.publish(&writer, missed.clone());

    away.return_home();
    for (seq, change) in (2..).zip(missed) {
        assert_eq!(next_change(&away.client), (away.at(seq), change));
    }
}

#[test]
fn a_change_can_be_resumed_from_for_7_days() {
    let home = Home::new();
    let publisher = Publisher::default();
    let (away, _steady) = Away::leave(&home, &publisher);
    let (writer, _) = home.connect();
    let missed = upsert("test_thread", "second", json!(2));
    publisher.publish(&writer, [missed.clone()]);
    home.advance_clock(WEEK - Duration::from_millis(1));
    let latest = upsert("test_thread", "third", json!(3));
    publisher.publish(&writer, [latest.clone()]);

    away.return_home();
    assert_eq!(next_change(&away.client), (away.at(2), missed));
    assert_eq!(next_change(&away.client), (away.at(3), latest));
}

#[test]
fn a_client_that_missed_a_change_7_days_ago_gets_a_snapshot() {
    let home = Home::new();
    let publisher = Publisher::default();
    let (away, _steady) = Away::leave(&home, &publisher);
    let (writer, _) = home.connect();
    publisher.publish(&writer, [delete("test_thread", "first")]);
    publisher.publish(&writer, [upsert("test_thread", "second", json!(2))]);
    home.advance_clock(WEEK);

    away.return_home();
    let (cursor, records) = next_snapshot(&away.client);
    assert_eq!(cursor, away.at(3));
    let expected = [record("test_thread", "second", json!(2))];
    assert_eq!(records, IndexRecords::from_iter(expected));

    let live = upsert("test_thread", "third", json!(3));
    publisher.publish(&writer, [live.clone()]);
    assert_eq!(next_change(&away.client), (away.at(4), live));
}

#[test]
fn a_client_that_missed_nothing_resumes_however_long_it_was_away() {
    let home = Home::new();
    let publisher = Publisher::default();
    let (away, _steady) = Away::leave(&home, &publisher);
    home.advance_clock(5 * WEEK);
    away.return_home();
    let (writer, _) = home.connect();
    let live = upsert("test_thread", "second", json!(2));
    publisher.publish(&writer, [live.clone()]);
    assert_eq!(next_change(&away.client), (away.at(2), live));
}

/// How the publisher's Steady runs while its clock is `by` ahead of the home's.
fn options_ahead(home: &Home, publisher: &Publisher, by: Duration) -> Options {
    let clock = home.options().clock;
    let by = i64::try_from(by.as_millis()).unwrap();
    Options {
        clock: Arc::new(move || Timestamp::from_unix_millis(clock().unix_millis() + by).unwrap()),
        ..publisher.options(home)
    }
}

// The session itself refuses to resume through a change that is too old. So only a clock that
// was wrong for a while shows that Steady no longer has it.
#[test]
fn changes_older_than_7_days_are_pruned() {
    let home = Home::new();
    let publisher = Publisher::default();
    let (away, steady) = Away::leave(&home, &publisher);
    let (writer, _) = home.connect();
    publisher.publish(&writer, [upsert("test_thread", "second", json!(2))]);
    drop(steady);
    let steady = home.start(options_ahead(&home, &publisher, WEEK));
    publisher.publish(&writer, [upsert("test_thread", "third", json!(3))]);
    drop(steady);

    let _steady = home.start(publisher.options(&home));
    away.return_home();
    let (cursor, records) = next_snapshot(&away.client);
    assert_eq!(cursor, away.at(3));
    let expected = [("first", 1), ("second", 2), ("third", 3)]
        .map(|(key, value)| record("test_thread", key, json!(value)));
    assert_eq!(records, IndexRecords::from_iter(expected));
}

// Such a change would otherwise keep every later one until its own date is 7 days past.
#[test]
fn a_change_from_a_clock_far_ahead_does_not_hold_up_pruning() {
    let home = Home::new();
    let publisher = Publisher::default();
    let (away, steady) = Away::leave(&home, &publisher);
    let (writer, _) = home.connect();
    drop(steady);
    let steady = home.start(options_ahead(&home, &publisher, 500 * WEEK));
    publisher.publish(&writer, [upsert("test_thread", "second", json!(2))]);
    drop(steady);

    let _steady = home.start(publisher.options(&home));
    publisher.publish(&writer, [upsert("test_thread", "third", json!(3))]);
    away.return_home();
    let (cursor, records) = next_snapshot(&away.client);
    assert_eq!(cursor, away.at(3));
    assert_eq!(records.get("test_thread", "second"), Some(&json!(2)));
}

#[test]
fn a_change_that_changes_nothing_is_not_sent() {
    let home = Home::new();
    let publisher = Publisher::default();
    let _steady = home.start(publisher.options(&home));
    let (writer, _) = home.connect();
    let first = upsert("test_thread", "a", json!({ "title": "A" }));
    publisher.publish(&writer, [first.clone()]);
    let (viewer, _) = home.connect();
    let (_, cursor, _) = subscribe(&viewer);

    publisher.publish(&writer, [first, delete("test_thread", "b")]);
    let last = delete("test_thread", "a");
    publisher.publish(&writer, [last.clone()]);
    assert_eq!(next_change(&viewer), (Cursor { seq: 2, ..cursor }, last));
}

#[test]
fn a_transaction_that_fails_leaves_no_change_behind() {
    let home = Home::new();
    let publisher = Publisher::default();
    let _steady = home.start(publisher.options(&home));
    let (viewer, _) = home.connect();
    let (_, cursor, _) = subscribe(&viewer);

    let (writer, _) = home.connect();
    let first = upsert("test_thread", "a", json!(1));
    // The client sends the request again, and then it succeeds.
    publisher.failures.store(1, Ordering::SeqCst);
    publisher.publish(&writer, [first.clone()]);
    let second = upsert("test_thread", "a", json!(2));
    publisher.publish(&writer, [second.clone()]);
    for (seq, change) in [(1, first), (2, second)] {
        assert_eq!(next_change(&viewer), (Cursor { seq, ..cursor }, change));
    }
}

/// An upsert of a `test_thread` with this key, which takes `len` bytes as JSON.
fn upsert_of_len(key: &str, len: usize) -> IndexChange {
    let empty = serde_json::to_vec(&record("test_thread", key, json!(""))).unwrap();
    upsert("test_thread", key, json!("x".repeat(len - empty.len())))
}

#[test]
fn a_record_too_large_to_send_is_refused_and_the_largest_arrives() {
    let home = Home::new();
    let publisher = Publisher::default();
    let _steady = home.start(publisher.options(&home));
    let (writer, _) = home.connect();
    let small = upsert("test_thread", "a", json!(1));
    publisher.publish(&writer, [small]);
    let (viewer, _) = home.connect();
    let (_, cursor, _) = subscribe(&viewer);

    let too_large = upsert_of_len("a", MAX_RECORD_LEN + 1);
    assert_eq!(publisher.publish_counting_refused(&writer, [too_large]), 1);
    let largest = upsert_of_len("b", MAX_RECORD_LEN);
    publisher.publish(&writer, [largest.clone()]);
    // The viewer is still connected, and the refused record changed nothing.
    let (at, change) = next_change(&viewer);
    assert_eq!(at, Cursor { seq: 2, ..cursor });
    assert!(change == largest, "the largest record arrives whole");

    let (late, _) = home.connect();
    let (_, cursor, records) = subscribe(&late);
    assert_eq!(cursor, at);
    assert_eq!(records.get("test_thread", "a"), Some(&json!(1)));
    assert!(records.get("test_thread", "b").is_some());
}

#[test]
fn a_restored_database_has_a_new_epoch_when_only_the_index_changed_since() {
    let home = Home::new();
    let publisher = Publisher::default();
    let database = home.paths().database();
    let copy = database.with_extension("copy");
    let steady = home.start(publisher.options(&home));
    let (viewer, _) = home.connect();
    let (subscription_id, cursor, _) = subscribe(&viewer);
    drop(steady);
    assert_eq!(next_event(&viewer), ClientEvent::Disconnected);
    fs::copy(&database, &copy).unwrap();

    let steady = home.start(publisher.options(&home));
    assert!(matches!(next_event(&viewer), ClientEvent::Connected { .. }));
    let subscribed = ClientEvent::Subscribed { subscription_id };
    assert_eq!(next_event(&viewer), subscribed);
    let (writer, _) = home.connect();
    publisher.publish(&writer, [upsert("test_thread", "a", json!(1))]);
    assert_eq!(next_change(&viewer).0, Cursor { seq: 1, ..cursor });
    drop(writer);
    drop(steady);
    assert_eq!(next_event(&viewer), ClientEvent::Disconnected);

    fs::copy(&copy, &database).unwrap();
    let _steady = home.start(publisher.options(&home));
    assert!(matches!(next_event(&viewer), ClientEvent::Connected { .. }));
    assert_eq!(next_event(&viewer), subscribed);
    let (restored, records) = next_snapshot(&viewer);
    assert_ne!(restored.epoch, cursor.epoch);
    assert_eq!(records, IndexRecords::new());
}
