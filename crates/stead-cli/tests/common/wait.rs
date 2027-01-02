//! Waiting for what a test expects.

use std::thread;
use std::time::{Duration, Instant};

/// How long a test waits for something that should happen soon, before it fails.
///
/// It is long because the machine that runs the tests may be busy with other test suites, and a
/// test that passes takes no longer for it. It stays below the fake harness's 30 s waits and
/// nextest's 120 s limit, so that a stuck wait fails with its own message.
pub const PATIENCE: Duration = Duration::from_secs(25);

/// Looks every few milliseconds until `find` returns something, or `None` after
/// [`PATIENCE`].
pub fn wait_for<T>(find: impl FnMut() -> Option<T>) -> Option<T> {
    wait_for_within(PATIENCE, find)
}

/// [`wait_for`], but giving up after `patience`.
pub fn wait_for_within<T>(patience: Duration, mut find: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + patience;
    loop {
        let found = find();
        if found.is_some() || Instant::now() >= deadline {
            return found;
        }
        thread::sleep(Duration::from_millis(5));
    }
}
