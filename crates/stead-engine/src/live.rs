//! Which Runs an engine drives, and how it reaches them.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use crate::run::RunId;

/// The Runs that an engine drives.
#[derive(Default)]
pub(crate) struct LiveRuns(RefCell<BTreeMap<RunId, Rc<Interrupt>>>);

impl LiveRuns {
    /// Takes a Run to drive, unless it is live already.
    pub(crate) fn claim(live: &Rc<Self>, id: &RunId) -> Option<Claim> {
        let mut runs = live.0.borrow_mut();
        if runs.contains_key(id) {
            return None;
        }
        let interrupt = Rc::<Interrupt>::default();
        runs.insert(id.clone(), Rc::clone(&interrupt));
        Some(Claim {
            live: Rc::clone(live),
            id: id.clone(),
            interrupt,
        })
    }

    /// Has the drive of a live Run look at once at what was done to the Run.
    pub(crate) fn interrupt(&self, id: &RunId) {
        if let Some(interrupt) = self.0.borrow().get(id) {
            interrupt.set.set(true);
            if let Some(waker) = interrupt.waker.take() {
                waker.wake();
            }
        }
    }
}

/// Tells a live drive that something was done to its Run.
#[derive(Default)]
pub(crate) struct Interrupt {
    set: Cell<bool>,
    waker: Cell<Option<Waker>>,
}

impl Interrupt {
    /// Whether there was one since this was last asked.
    pub(crate) fn take(&self) -> bool {
        self.set.take()
    }

    pub(crate) fn poll(&self, cx: &Context<'_>) -> Poll<()> {
        if self.take() {
            return Poll::Ready(());
        }
        self.waker.set(Some(cx.waker().clone()));
        Poll::Pending
    }
}

/// Keeps a Run from being driven twice at once.
pub(crate) struct Claim {
    live: Rc<LiveRuns>,
    id: RunId,
    pub(crate) interrupt: Rc<Interrupt>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.live.0.borrow_mut().remove(&self.id);
    }
}
