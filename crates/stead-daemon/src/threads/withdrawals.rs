//! Waiting for a Harness to say whether a message was taken back in time.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// Tells the requests that wait for a withdrawal when one is settled.
#[derive(Default)]
pub struct Withdrawals {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// How many commits have settled some.
    settled: u64,
    is_stopping: bool,
}

impl Withdrawals {
    /// Notes that a commit settled a withdrawal, whichever it was.
    pub fn settled(&self) {
        self.lock().settled += 1;
        self.changed.notify_all();
    }

    /// Has nobody wait any more, because Steady is stopping.
    pub fn stop(&self) {
        self.lock().is_stopping = true;
        self.changed.notify_all();
    }

    /// How many commits have settled a withdrawal so far.
    pub fn count(&self) -> u64 {
        self.lock().settled
    }

    /// Waits until more than `count` commits have settled one. Returns whether they have, and
    /// `false` when Steady is stopping.
    pub fn wait_past(&self, count: u64) -> bool {
        let state = self.lock();
        let state = self
            .changed
            .wait_while(state, |state| !state.is_stopping && state.settled <= count)
            .unwrap_or_else(PoisonError::into_inner);
        !state.is_stopping
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
