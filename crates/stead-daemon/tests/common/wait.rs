//! Waiting for what a test expects, and reading what Steady sends a client.

use std::thread;
use std::time::{Duration, Instant};

use stead_client::{Client, ClientEvent, RequestId};
use stead_protocol::environment_index::IndexChange;
use stead_protocol::request::Outcome;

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
