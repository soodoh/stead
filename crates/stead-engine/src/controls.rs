//! What is done to a Run from outside it: starting, resuming, moving, rerunning and cancelling.

use crate::engine::{Engine, RunError};
use crate::host::WorkflowHost;
use crate::journal::{JournalStore, TimerTarget, VersionSource};
use crate::load::LoadedFolder;
use crate::queues::{
    merge_wake, release_run_concurrency, release_run_pools, remove_run_call_timers,
    try_acquire_concurrency,
};
use crate::run::{NewRun, Run, RunEnd, RunId, RunOutcome, RunState};
use crate::version::VersionHash;

impl<H: WorkflowHost + 'static> Engine<H> {
    /// Records a new Run, pinned to the newest version of its Workflow, and returns its id.
    /// [`Self::drive`] then runs it.
    ///
    /// If a Run of that Workflow has the key already, this returns that Run's id instead.
    pub async fn start(&self, new: NewRun) -> Result<RunId, RunError<H::JournalError>> {
        let folder = self.host.workflows();
        let target = newest_workflow(&folder, &new.workflow)
            .ok_or_else(|| RunError::UnknownWorkflow(new.workflow.clone()))?;
        let run = new_run(new, &target.source, self.host.now());
        let put = self
            .host
            .transact(move |tx| put_new_run(tx, run, &target))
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
                let Some(target) = newest_workflow(&folder, &old.workflow) else {
                    return Ok(Err(RunError::UnknownWorkflow(old.workflow)));
                };
                let again = NewRun {
                    id: new,
                    workflow: old.workflow,
                    key: None,
                    payload: old.payload,
                };
                let mut run = new_run(again, &target.source, now);
                run.subject = old.subject;
                let put = put_new_run(tx, run, &target)?;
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

/// The newest version source and concurrency cap of a Workflow in a [`LoadedFolder`].
#[derive(Clone)]
pub(crate) struct NewestWorkflow {
    pub(crate) source: VersionSource,
    pub(crate) concurrency: Option<u32>,
}

/// The newest source and concurrency cap of a Workflow, unless the folder no longer has it.
pub(crate) fn newest_workflow(folder: &LoadedFolder, workflow: &str) -> Option<NewestWorkflow> {
    let registered = folder.workflow(workflow)?;
    let entry = folder
        .entry(&registered.entry_path)
        .expect("a registered Workflow's entry point is loaded");
    Some(NewestWorkflow {
        source: VersionSource {
            version: entry.version.clone(),
            entry_path: entry.path.clone(),
            sources: entry.sources.clone(),
        },
        concurrency: registered.definition.concurrency,
    })
}

/// Keeps the newest source of a Workflow for a Run to move to, and returns its version.
fn keep_newest<S: JournalStore>(
    tx: &mut S,
    folder: &LoadedFolder,
    workflow: &str,
) -> Result<Option<VersionHash>, S::Error> {
    let Some(target) = newest_workflow(folder, workflow) else {
        return Ok(None);
    };
    tx.put_version(&target.source)?;
    Ok(Some(target.source.version))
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
    target: &NewestWorkflow,
) -> Result<PutRun, S::Error> {
    if let Some(key) = &run.key
        && let Some(existing) = tx.run_by_key(&run.workflow, key)?
    {
        return Ok(PutRun {
            id: existing.id,
            wake: false,
        });
    }
    let wake = if let Some(limit) = target.concurrency {
        let outcome = try_acquire_concurrency(tx, &run.workflow, &run.id, limit)?;
        if !outcome.acquired {
            run.state = RunState::Waiting;
        }
        outcome.acquired
    } else {
        true
    };
    tx.put_version(&target.source)?;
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
    let mut wake = release_run_pools(tx, &run.id, false)?;
    mark_running(tx, run)?;
    if over {
        merge_wake(&mut wake, finish_run(tx, run, now)?);
        return Ok(Cancel::Over { wake });
    }
    merge_wake(
        &mut wake,
        release_run_concurrency(tx, &run.workflow, &run.id, true)?,
    );
    run.stop_agents = true;
    Ok(Cancel::CleansUp { wake })
}

/// Ends a Run whose body has ended and whose `onEnd` is done or given up.
pub(crate) fn finish_run<S: JournalStore>(
    tx: &mut S,
    run: &mut Run,
    now: i64,
) -> Result<Vec<RunId>, S::Error> {
    remove_run_call_timers(tx, &run.id, false)?;
    let mut wake = release_run_pools(tx, &run.id, false)?;
    merge_wake(
        &mut wake,
        release_run_concurrency(tx, &run.workflow, &run.id, false)?,
    );
    if let Some(end) = &run.end {
        run.state = end.outcome.into();
    }
    run.finished_at = Some(now);
    run.upgrade_to = None;
    Ok(wake)
}
