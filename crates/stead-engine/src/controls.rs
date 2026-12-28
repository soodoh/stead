//! What is done to a Run from outside it: starting, resuming, moving, rerunning and cancelling.

use crate::engine::{Engine, RunError};
use crate::host::WorkflowHost;
use crate::journal::{JournalStore, TimerTarget, VersionSource};
use crate::load::LoadedFolder;
use crate::run::{NewRun, Run, RunEnd, RunId, RunOutcome, RunState};

impl<H: WorkflowHost + 'static> Engine<H> {
    /// Records a new Run, pinned to the newest version of its Workflow, and returns its id.
    /// [`Self::drive`] then runs it.
    ///
    /// If a Run of that Workflow has the key already, this returns that Run's id instead.
    pub async fn start(&self, new: NewRun) -> Result<RunId, RunError<H::JournalError>> {
        let source = newest_source(&self.host.workflows(), &new.workflow)
            .ok_or_else(|| RunError::UnknownWorkflow(new.workflow.clone()))?;
        let asked = new.id.clone();
        let run = new_run(new, &source, self.host.now());
        let id = self
            .host
            .transact(move |tx| put_new_run(tx, run, &source))
            .await
            .map_err(RunError::Journal)?;
        if id == asked {
            self.host.wake(&id);
        }
        Ok(id)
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
            if !is_paused(run) {
                return Ok(Err(RunError::WrongState(run.state)));
            }
            if latest {
                let Some(source) = newest_source(folder, &run.workflow) else {
                    return Ok(Err(RunError::UnknownWorkflow(run.workflow.clone())));
                };
                tx.put_version(&source)?;
                run.version = source.version;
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
            if is_paused(run) {
                return Ok(Err(RunError::WrongState(run.state)));
            }
            let Some(source) = newest_source(folder, &run.workflow) else {
                return Ok(Err(RunError::UnknownWorkflow(run.workflow.clone())));
            };
            tx.put_version(&source)?;
            run.upgrade_to = Some(source.version).filter(|newest| *newest != run.version);
            Ok(Ok(()))
        })
        .await
    }

    /// Starts a new Run like this one: with its payload and its subject, on the newest version. It
    /// has no key, because the old Run keeps that.
    pub async fn rerun(&self, id: &RunId, new: RunId) -> Result<(), RunError<H::JournalError>> {
        let folder = self.host.workflows();
        let now = self.host.now();
        let (id, started) = (id.clone(), new.clone());
        self.host
            .transact(move |tx| {
                let Some(old) = tx.run(&id)? else {
                    return Ok(Err(RunError::UnknownRun(id)));
                };
                let Some(source) = newest_source(&folder, &old.workflow) else {
                    return Ok(Err(RunError::UnknownWorkflow(old.workflow)));
                };
                let again = NewRun {
                    id: new,
                    workflow: old.workflow,
                    key: None,
                    payload: old.payload,
                };
                let mut run = new_run(again, &source, now);
                run.subject = old.subject;
                put_new_run(tx, run, &source)?;
                Ok(Ok(()))
            })
            .await
            .map_err(RunError::Journal)??;
        self.host.wake(&started);
        Ok(())
    }

    /// Cancels a Run, and returns the state it is then in.
    ///
    /// Its body stops at once, wherever it is: a program that a Step runs is cut off. The Run is
    /// then still [`RunState::Running`], and [`Self::drive`] stops its agents and runs its `onEnd`.
    ///
    /// If its body had ended already, the Run finishes as it was going to. But if its `onEnd` has
    /// failed and the Run is paused or held, it is over at once, without another try.
    pub async fn cancel(
        &self,
        id: &RunId,
        reason: impl Into<String>,
    ) -> Result<RunState, RunError<H::JournalError>> {
        let now = self.host.now();
        let reason = reason.into();
        let (state, drive) = self
            .change(id, move |tx, run, _| {
                let drive = cancel_run(tx, run, reason, now)?;
                Ok(Ok((run.state, drive)))
            })
            .await?;
        if drive {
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

fn is_paused(run: &Run) -> bool {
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

/// Writes a new Run and returns its id, or returns the id of the Run that has its key already.
pub(crate) fn put_new_run<S: JournalStore>(
    tx: &mut S,
    run: Run,
    source: &VersionSource,
) -> Result<RunId, S::Error> {
    if let Some(key) = &run.key
        && let Some(existing) = tx.run_by_key(&run.workflow, key)?
    {
        return Ok(existing.id);
    }
    tx.put_version(source)?;
    tx.put_run(&run)?;
    Ok(run.id)
}

/// Cancels a Run that isn't over, as [`Engine::cancel`] says. Returns whether it now has to be
/// driven. The caller writes the Run.
pub(crate) fn cancel_run<S: JournalStore>(
    tx: &mut S,
    run: &mut Run,
    reason: String,
    now: i64,
) -> Result<bool, S::Error> {
    let in_body = run.end.is_none();
    if !in_body && !is_paused(run) {
        return Ok(false);
    }
    run.end = Some(RunEnd {
        outcome: RunOutcome::Cancelled,
        reason: Some(reason),
    });
    run.resumes = 0;
    let suspended = run.state == RunState::Suspended;
    mark_running(tx, run)?;
    if in_body {
        run.stop_agents = true;
        if suspended {
            run.state = RunState::Suspended;
        }
    } else {
        finish_run(run, now);
    }
    Ok(in_body)
}

/// Ends a Run whose body has ended and whose `onEnd` is done or given up.
pub(crate) fn finish_run(run: &mut Run, now: i64) {
    if let Some(end) = &run.end {
        run.state = end.outcome.into();
    }
    run.finished_at = Some(now);
    run.upgrade_to = None;
}
