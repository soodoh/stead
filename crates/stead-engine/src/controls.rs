//! What is done to a Run from outside it: starting, resuming, moving, rerunning and cancelling.

use std::collections::BTreeSet;

use crate::engine::{Engine, RunError};
use crate::host::WorkflowHost;
use crate::journal::{ConcurrencyPlace, JournalStore, PoolPlace, TimerTarget, VersionSource};
use crate::load::LoadedFolder;
use crate::run::{NewRun, Run, RunEnd, RunId, RunOutcome, RunState};
use crate::version::VersionHash;

impl<H: WorkflowHost + 'static> Engine<H> {
    /// Records a new Run, pinned to the newest version of its Workflow, and returns its id.
    /// [`Self::drive`] then runs it.
    ///
    /// If a Run of that Workflow has the key already, this returns that Run's id instead.
    pub async fn start(&self, new: NewRun) -> Result<RunId, RunError<H::JournalError>> {
        let folder = self.host.workflows();
        let source = newest_source(&folder, &new.workflow)
            .ok_or_else(|| RunError::UnknownWorkflow(new.workflow.clone()))?;
        let concurrency = workflow_concurrency(&folder, &new.workflow);
        let run = new_run(new, &source, self.host.now());
        let put = self
            .host
            .transact(move |tx| put_new_run(tx, run, &source, concurrency))
            .await
            .map_err(RunError::Journal)?;
        if put.wake {
            self.host.wake(&put.id);
        }
        Ok(put.id)
    }

    /// Has a paused or held Run go on now. It retries the calls that failed.
    pub async fn resume(&self, id: &RunId) -> Result<(), RunError<H::JournalError>> {
        self.unpause(id, false).await
    }

    /// Moves a paused or held Run to the newest version of its Workflow, and has it go on now. It
    /// reuses the result of every durable call whose name still exists.
    pub async fn resume_latest(&self, id: &RunId) -> Result<(), RunError<H::JournalError>> {
        self.unpause(id, true).await
    }

    async fn unpause(&self, id: &RunId, latest: bool) -> Result<(), RunError<H::JournalError>> {
        self.change(id, move |tx, run, folder| {
            if !is_paused_or_held(run) {
                return Ok(Err(RunError::WrongState(run.state)));
            }
            if latest {
                let Some(newest) = keep_newest(tx, folder, &run.workflow)? else {
                    return Ok(Err(RunError::UnknownWorkflow(run.workflow.clone())));
                };
                run.version = newest;
                run.upgrade_to = None;
            }
            mark_running(tx, run)?;
            Ok(Ok(()))
        })
        .await?;
        self.host.wake(id);
        Ok(())
    }

    /// Moves a Run that isn't paused or held to the newest version of its Workflow, at its next
    /// durable call. The Steps that run by then finish first.
    pub async fn upgrade(&self, id: &RunId) -> Result<(), RunError<H::JournalError>> {
        self.change(id, |tx, run, folder| {
            if is_paused_or_held(run) {
                return Ok(Err(RunError::WrongState(run.state)));
            }
            let Some(newest) = keep_newest(tx, folder, &run.workflow)? else {
                return Ok(Err(RunError::UnknownWorkflow(run.workflow.clone())));
            };
            run.upgrade_to = (newest != run.version).then_some(newest);
            Ok(Ok(()))
        })
        .await
    }

    /// Starts a new Run like this one: with its payload and its subject, on the newest version. It
    /// has no key, because the old Run keeps that.
    pub async fn rerun(&self, id: &RunId, new: RunId) -> Result<(), RunError<H::JournalError>> {
        let folder = self.host.workflows();
        let now = self.host.now();
        let id = id.clone();
        let put = self
            .host
            .transact(move |tx| {
                let Some(old) = tx.run(&id)? else {
                    return Ok(Err(RunError::UnknownRun(id)));
                };
                let Some(source) = newest_source(&folder, &old.workflow) else {
                    return Ok(Err(RunError::UnknownWorkflow(old.workflow)));
                };
                let concurrency = workflow_concurrency(&folder, &old.workflow);
                let again = NewRun {
                    id: new,
                    workflow: old.workflow,
                    key: None,
                    payload: old.payload,
                };
                let mut run = new_run(again, &source, now);
                run.subject = old.subject;
                let put = put_new_run(tx, run, &source, concurrency)?;
                Ok(Ok(put))
            })
            .await
            .map_err(RunError::Journal)??;
        if put.wake {
            self.host.wake(&put.id);
        }
        Ok(())
    }

    /// Cancels a Run, and returns the state it is then in.
    ///
    /// Its body stops at once, wherever it is: a program that a Step runs is cut off. The Run is
    /// then [`RunState::Running`], and [`Self::drive`] stops its agents and runs its `onEnd`.
    ///
    /// A Run whose `onEnd` is at work can't be cancelled, because that would cut off its clean-up.
    /// This fails with [`RunError::Ending`] then. But if that `onEnd` has failed and the Run is
    /// paused or held, the Run is over at once, without another try.
    pub async fn cancel(
        &self,
        id: &RunId,
        reason: impl Into<String>,
    ) -> Result<RunState, RunError<H::JournalError>> {
        let now = self.host.now();
        let reason = reason.into();
        let (state, wake) = self
            .change(id, move |tx, run, _| {
                Ok(match cancel_run(tx, run, reason, now)? {
                    Cancel::TooLate(outcome) => Err(RunError::Ending(outcome)),
                    Cancel::CleansUp { wake } | Cancel::Over { wake } => Ok((run.state, wake)),
                })
            })
            .await?;
        for waiter in &wake {
            self.live.interrupt(waiter);
            self.host.wake(waiter);
        }
        if state == RunState::Running {
            self.live.interrupt(id);
            self.host.wake(id);
        }
        Ok(state)
    }

    /// Changes a Run that isn't over.
    async fn change<T: Send + 'static>(
        &self,
        id: &RunId,
        work: impl for<'t> FnOnce(
            &mut H::Tx<'t>,
            &mut Run,
            &LoadedFolder,
        )
            -> Result<Result<T, RunError<H::JournalError>>, H::JournalError>
        + Send
        + 'static,
    ) -> Result<T, RunError<H::JournalError>> {
        let folder = self.host.workflows();
        let id = id.clone();
        self.host
            .transact(move |tx| {
                let Some(mut run) = tx.run(&id)? else {
                    return Ok(Err(RunError::UnknownRun(id)));
                };
                if run.state.is_finished() {
                    return Ok(Err(RunError::Finished(run.state)));
                }
                let done = work(tx, &mut run, &folder)?;
                if done.is_ok() {
                    tx.put_run(&run)?;
                }
                Ok(done)
            })
            .await
            .map_err(RunError::Journal)?
    }
}

fn is_paused_or_held(run: &Run) -> bool {
    matches!(run.state, RunState::Paused | RunState::Held)
}

/// Has a Run's code go on, whatever stopped it.
pub(crate) fn mark_running<S: JournalStore>(tx: &mut S, run: &mut Run) -> Result<(), S::Error> {
    tx.remove_timer(&TimerTarget::Resume {
        run: run.id.clone(),
    })?;
    run.state = RunState::Running;
    run.error = None;
    Ok(())
}

/// The concurrency cap of the newest version of a Workflow, if set.
pub(crate) fn workflow_concurrency(folder: &LoadedFolder, workflow: &str) -> Option<u32> {
    folder.workflow(workflow)?.definition.concurrency
}

/// The newest source of a Workflow, unless the folder no longer has it.
pub(crate) fn newest_source(folder: &LoadedFolder, workflow: &str) -> Option<VersionSource> {
    let entry = folder
        .entry(&folder.workflow(workflow)?.entry_path)
        .expect("a registered Workflow's entry point is loaded");
    Some(VersionSource {
        version: entry.version.clone(),
        entry_path: entry.path.clone(),
        sources: entry.sources.clone(),
    })
}

/// Keeps the newest source of a Workflow for a Run to move to, and returns its version.
fn keep_newest<S: JournalStore>(
    tx: &mut S,
    folder: &LoadedFolder,
    workflow: &str,
) -> Result<Option<VersionHash>, S::Error> {
    let Some(source) = newest_source(folder, workflow) else {
        return Ok(None);
    };
    tx.put_version(&source)?;
    Ok(Some(source.version))
}

pub(crate) fn new_run(new: NewRun, source: &VersionSource, now: i64) -> Run {
    Run {
        id: new.id,
        workflow: new.workflow,
        key: new.key,
        version: source.version.clone(),
        upgrade_to: None,
        payload: new.payload,
        title: None,
        tags: Vec::new(),
        subject: None,
        state: RunState::Running,
        end: None,
        stop_agents: false,
        result: None,
        error: None,
        resumes: 0,
        created_at: now,
        started_at: None,
        finished_at: None,
    }
}

/// The result of recording a new Run.
pub(crate) struct PutRun {
    /// The id of the Run (newly created, or the existing one with the same key).
    pub(crate) id: RunId,
    /// Whether this Run is newly created and ready to drive now (not queued on `concurrency`).
    pub(crate) wake: bool,
}

/// Writes a new Run and returns its id, or returns the id of the Run that has its key already.
pub(crate) fn put_new_run<S: JournalStore>(
    tx: &mut S,
    mut run: Run,
    source: &VersionSource,
    concurrency: Option<u32>,
) -> Result<PutRun, S::Error> {
    if let Some(key) = &run.key
        && let Some(existing) = tx.run_by_key(&run.workflow, key)?
    {
        return Ok(PutRun {
            id: existing.id,
            wake: false,
        });
    }
    let wake = if let Some(limit) = concurrency {
        let (acquired, _) = try_acquire_concurrency(tx, &run.workflow, &run.id, limit)?;
        if !acquired {
            run.state = RunState::Waiting;
        }
        acquired
    } else {
        true
    };
    tx.put_version(source)?;
    tx.put_run(&run)?;
    Ok(PutRun { id: run.id, wake })
}

/// What cancelling a Run did.
pub(crate) enum Cancel {
    /// The Run has to be driven, which stops its agents and runs its `onEnd`.
    CleansUp { wake: Vec<RunId> },
    /// The Run is over.
    Over { wake: Vec<RunId> },
    /// Nothing: its body has ended like this, and its `onEnd` is at work.
    TooLate(RunOutcome),
}

/// Cancels a Run that isn't over, as [`Engine::cancel`] says. The caller writes the Run.
pub(crate) fn cancel_run<S: JournalStore>(
    tx: &mut S,
    run: &mut Run,
    reason: String,
    now: i64,
) -> Result<Cancel, S::Error> {
    // `onEnd` doesn't run before the agents have stopped.
    let on_end_began = run.end.as_ref().filter(|_| !run.stop_agents);
    if let Some(end) = on_end_began
        && !is_paused_or_held(run)
    {
        return Ok(Cancel::TooLate(end.outcome));
    }
    let over = on_end_began.is_some();
    run.end = Some(RunEnd {
        outcome: RunOutcome::Cancelled,
        reason: Some(reason),
    });
    run.resumes = 0;
    remove_run_call_timers(tx, &run.id, false)?;
    let mut wake = release_run_pools(tx, &run.id)?;
    mark_running(tx, run)?;
    if over {
        merge_wake(&mut wake, finish_run(tx, run, now)?);
        return Ok(Cancel::Over { wake });
    }
    merge_wake(
        &mut wake,
        remove_waiting_concurrency(tx, &run.workflow, &run.id)?,
    );
    run.stop_agents = true;
    Ok(Cancel::CleansUp { wake })
}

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

/// Tries to acquire or confirm a Run's place in a Pool in strict FIFO arrival order.
///
/// Returns `(acquired, wake)` where `wake` contains the next waiting Run in the Pool when this call
/// transitions from waiting to holding (so a waiter behind it can proceed if its own limit allows).
pub(crate) fn try_acquire_pool<S: JournalStore>(
    tx: &mut S,
    pool: &str,
    run: &RunId,
    call: &str,
    limit: u32,
) -> Result<(bool, Vec<RunId>), S::Error> {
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
        return Ok((true, Vec::new()));
    }
    let held_count = places.iter().filter(|place| place.held).count();
    let waiters_ahead = places[..pos].iter().filter(|place| !place.held).count();
    if waiters_ahead == 0 && held_count < limit as usize {
        places[pos].held = true;
        tx.put_pool_place(&places[pos])?;
        let wake = next_pool_waiter_in(&places, Some(run))
            .into_iter()
            .collect();
        return Ok((true, wake));
    }
    Ok((false, Vec::new()))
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
    Ok(next_pool_waiter_in(&remaining, Some(run))
        .into_iter()
        .collect())
}

/// Releases every Pool place a Run holds or waits for, and returns the next waiting Run in each
/// affected Pool.
pub(crate) fn release_run_pools<S: JournalStore>(
    tx: &mut S,
    run: &RunId,
) -> Result<Vec<RunId>, S::Error> {
    let places = tx.run_pool_places(run)?;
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
        if let Some(next) = next_pool_waiter_in(&remaining, Some(run))
            && !wake.contains(&next)
        {
            wake.push(next);
        }
    }
    Ok(wake)
}

fn next_pool_waiter_in(places: &[PoolPlace], exclude: Option<&RunId>) -> Option<RunId> {
    places
        .iter()
        .find(|place| !place.held && exclude != Some(&place.run))
        .map(|place| place.run.clone())
}

/// Tries to acquire or confirm a Run's slot in its Workflow's `concurrency` cap in FIFO order.
///
/// Returns `(acquired, wake)` where `wake` contains the next queued Run if another slot remains
/// free after this acquisition.
pub(crate) fn try_acquire_concurrency<S: JournalStore>(
    tx: &mut S,
    workflow: &str,
    run: &RunId,
    limit: u32,
) -> Result<(bool, Vec<RunId>), S::Error> {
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
        return Ok((true, Vec::new()));
    }
    let held_count = places.iter().filter(|place| place.held).count();
    let waiters_ahead = places[..pos].iter().filter(|place| !place.held).count();
    if waiters_ahead == 0 && held_count < limit as usize {
        places[pos].held = true;
        tx.put_concurrency_place(&places[pos])?;
        let wake = if held_count + 1 < limit as usize {
            next_concurrency_waiter_in(&places, Some(run))
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };
        return Ok((true, wake));
    }
    Ok((false, Vec::new()))
}

/// Releases a Run's concurrency slot (held or queued) and returns the next waiting Run, if any.
pub(crate) fn release_run_concurrency<S: JournalStore>(
    tx: &mut S,
    workflow: &str,
    run: &RunId,
) -> Result<Vec<RunId>, S::Error> {
    let places = tx.concurrency_places(workflow)?;
    if !places.iter().any(|place| place.run == *run) {
        return Ok(Vec::new());
    }
    tx.remove_concurrency_place(workflow, run)?;
    let remaining = tx.concurrency_places(workflow)?;
    Ok(next_concurrency_waiter_in(&remaining, Some(run))
        .into_iter()
        .collect())
}

/// Removes a queued (not yet holding) Run from its Workflow's concurrency queue when cancelled.
fn remove_waiting_concurrency<S: JournalStore>(
    tx: &mut S,
    workflow: &str,
    run: &RunId,
) -> Result<Vec<RunId>, S::Error> {
    let places = tx.concurrency_places(workflow)?;
    if !places.iter().any(|place| place.run == *run && !place.held) {
        return Ok(Vec::new());
    }
    tx.remove_concurrency_place(workflow, run)?;
    let remaining = tx.concurrency_places(workflow)?;
    Ok(next_concurrency_waiter_in(&remaining, Some(run))
        .into_iter()
        .collect())
}

fn next_concurrency_waiter_in(
    places: &[ConcurrencyPlace],
    exclude: Option<&RunId>,
) -> Option<RunId> {
    places
        .iter()
        .find(|place| !place.held && exclude != Some(&place.run))
        .map(|place| place.run.clone())
}

pub(crate) fn merge_wake(into: &mut Vec<RunId>, more: Vec<RunId>) {
    for run in more {
        if !into.contains(&run) {
            into.push(run);
        }
    }
}

/// Ends a Run whose body has ended and whose `onEnd` is done or given up.
pub(crate) fn finish_run<S: JournalStore>(
    tx: &mut S,
    run: &mut Run,
    now: i64,
) -> Result<Vec<RunId>, S::Error> {
    remove_run_call_timers(tx, &run.id, false)?;
    let mut wake = release_run_pools(tx, &run.id)?;
    merge_wake(
        &mut wake,
        release_run_concurrency(tx, &run.workflow, &run.id)?,
    );
    if let Some(end) = &run.end {
        run.state = end.outcome.into();
    }
    run.finished_at = Some(now);
    run.upgrade_to = None;
    Ok(wake)
}
