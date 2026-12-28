//! Shared FIFO queue operations for named Pools and Workflow `concurrency` caps, plus durable-call
//! timer cleanup.

use std::collections::BTreeSet;

use crate::journal::{ConcurrencyPlace, JournalStore, PoolPlace, TimerTarget};
use crate::run::RunId;

/// Clears any pending durable-call timers of a Run. When `only_body` is true, timers of `onEnd`
/// calls are left alone.
pub(crate) fn remove_run_call_timers<S: JournalStore>(
    tx: &mut S,
    run: &RunId,
    only_body: bool,
) -> Result<(), S::Error> {
    for call in tx.calls(run)? {
        if call.settled.is_none() && (!only_body || !call.on_end) {
            tx.remove_timer(&TimerTarget::Call {
                run: run.clone(),
                call: call.name,
            })?;
        }
    }
    Ok(())
}

/// What happened when a Run tried to acquire a place in a FIFO queue.
pub(crate) struct AcquireOutcome {
    /// Whether the Run holds a place after this call.
    pub(crate) acquired: bool,
    /// Whether the Run already held the place before this call.
    pub(crate) was_held: bool,
    /// Waiting Runs to wake because this call changed the head of the queue.
    pub(crate) wake: Vec<RunId>,
}

/// Checks whether the entry at `pos` in a FIFO slice can acquire under `limit`.
///
/// Strict FIFO: an unheld entry may acquire only when no other unheld entry sits ahead of it and
/// fewer than `limit` entries are currently held.
fn can_acquire_fifo<T>(
    places: &[T],
    pos: usize,
    limit: u32,
    is_held: impl Fn(&T) -> bool,
) -> (bool, usize) {
    let held_count = places.iter().filter(|place| is_held(place)).count();
    let waiters_ahead = places[..pos].iter().filter(|place| !is_held(place)).count();
    (
        waiters_ahead == 0 && held_count < limit as usize,
        held_count,
    )
}

fn next_waiter<T>(
    places: &[T],
    exclude: &RunId,
    is_held: impl Fn(&T) -> bool,
    run_of: impl Fn(&T) -> &RunId,
) -> Option<RunId> {
    places
        .iter()
        .find(|place| !is_held(place) && run_of(place) != exclude)
        .map(|place| run_of(place).clone())
}

/// Tries to acquire or confirm a Run's place in a named Pool in strict FIFO arrival order.
///
/// When this call transitions from waiting to holding, it wakes the next waiter in the Pool so a
/// waiter behind it can check its own caller-supplied `limit`.
pub(crate) fn try_acquire_pool<S: JournalStore>(
    tx: &mut S,
    pool: &str,
    run: &RunId,
    call: &str,
    limit: u32,
) -> Result<AcquireOutcome, S::Error> {
    let mut places = tx.pool_places(pool)?;
    let pos = match places
        .iter()
        .position(|place| place.run == *run && place.call == call)
    {
        Some(pos) => pos,
        None => {
            let place = PoolPlace {
                pool: pool.to_owned(),
                run: run.clone(),
                call: call.to_owned(),
                held: false,
            };
            tx.put_pool_place(&place)?;
            places.push(place);
            places.len() - 1
        }
    };
    if places[pos].held {
        return Ok(AcquireOutcome {
            acquired: true,
            was_held: true,
            wake: Vec::new(),
        });
    }
    let (can_acquire, _) = can_acquire_fifo(&places, pos, limit, |p| p.held);
    if can_acquire {
        places[pos].held = true;
        tx.put_pool_place(&places[pos])?;
        let wake = next_waiter(&places, run, |p| p.held, |p| &p.run)
            .into_iter()
            .collect();
        return Ok(AcquireOutcome {
            acquired: true,
            was_held: false,
            wake,
        });
    }
    Ok(AcquireOutcome {
        acquired: false,
        was_held: false,
        wake: Vec::new(),
    })
}

/// Releases one Pool place and returns the next waiting Run in that Pool, if any.
pub(crate) fn release_pool_place<S: JournalStore>(
    tx: &mut S,
    pool: &str,
    run: &RunId,
    call: &str,
) -> Result<Vec<RunId>, S::Error> {
    tx.remove_pool_place(pool, run, call)?;
    let remaining = tx.pool_places(pool)?;
    Ok(next_waiter(&remaining, run, |p| p.held, |p| &p.run)
        .into_iter()
        .collect())
}

/// Releases Pool places a Run holds or waits for (or only queued unheld places when `only_waiting`
/// is true), and returns the next waiting Run in each affected Pool.
pub(crate) fn release_run_pools<S: JournalStore>(
    tx: &mut S,
    run: &RunId,
    only_waiting: bool,
) -> Result<Vec<RunId>, S::Error> {
    let places: Vec<PoolPlace> = tx
        .run_pool_places(run)?
        .into_iter()
        .filter(|place| !only_waiting || !place.held)
        .collect();
    if places.is_empty() {
        return Ok(Vec::new());
    }
    let mut pools = BTreeSet::new();
    for place in places {
        tx.remove_pool_place(&place.pool, &place.run, &place.call)?;
        pools.insert(place.pool);
    }
    let mut wake = Vec::new();
    for pool in pools {
        let remaining = tx.pool_places(&pool)?;
        if let Some(next) = next_waiter(&remaining, run, |p| p.held, |p| &p.run)
            && !wake.contains(&next)
        {
            wake.push(next);
        }
    }
    Ok(wake)
}

/// Tries to acquire or confirm a Run's slot in its Workflow's `concurrency` cap in FIFO order.
///
/// When this call transitions from waiting to holding, it wakes the next queued Run so a Run
/// pinned to a newer version with a higher `concurrency` cap can also acquire if a slot is open.
pub(crate) fn try_acquire_concurrency<S: JournalStore>(
    tx: &mut S,
    workflow: &str,
    run: &RunId,
    limit: u32,
) -> Result<AcquireOutcome, S::Error> {
    let mut places = tx.concurrency_places(workflow)?;
    let pos = match places.iter().position(|place| place.run == *run) {
        Some(pos) => pos,
        None => {
            let place = ConcurrencyPlace {
                workflow: workflow.to_owned(),
                run: run.clone(),
                held: false,
            };
            tx.put_concurrency_place(&place)?;
            places.push(place);
            places.len() - 1
        }
    };
    if places[pos].held {
        return Ok(AcquireOutcome {
            acquired: true,
            was_held: true,
            wake: Vec::new(),
        });
    }
    let (can_acquire, _) = can_acquire_fifo(&places, pos, limit, |p| p.held);
    if can_acquire {
        places[pos].held = true;
        tx.put_concurrency_place(&places[pos])?;
        let wake = next_waiter(&places, run, |p| p.held, |p| &p.run)
            .into_iter()
            .collect();
        return Ok(AcquireOutcome {
            acquired: true,
            was_held: false,
            wake,
        });
    }
    Ok(AcquireOutcome {
        acquired: false,
        was_held: false,
        wake: Vec::new(),
    })
}

/// Releases a Run's concurrency slot (or only its queued entry when `only_waiting` is true) and
/// returns the next waiting Run, if any.
pub(crate) fn release_run_concurrency<S: JournalStore>(
    tx: &mut S,
    workflow: &str,
    run: &RunId,
    only_waiting: bool,
) -> Result<Vec<RunId>, S::Error> {
    let places = tx.concurrency_places(workflow)?;
    let matches = places
        .iter()
        .any(|place| place.run == *run && (!only_waiting || !place.held));
    if !matches {
        return Ok(Vec::new());
    }
    tx.remove_concurrency_place(workflow, run)?;
    let remaining = tx.concurrency_places(workflow)?;
    Ok(next_waiter(&remaining, run, |p| p.held, |p| &p.run)
        .into_iter()
        .collect())
}

/// Appends unique Run ids from `more` into `into`.
pub(crate) fn merge_wake(into: &mut Vec<RunId>, more: Vec<RunId>) {
    for run in more {
        if !into.contains(&run) {
            into.push(run);
        }
    }
}
