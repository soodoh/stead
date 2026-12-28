//! Running Runs: the loop that advances a Run's code, records what it does, and replays it.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::future::{poll_fn, ready};
use std::pin::Pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::{Value, json};

use crate::console::{ConsoleCapture, ConsoleLevel, ConsoleLog};
use crate::controls::{NewestWorkflow, finish_run, mark_running, new_run, newest_workflow};
use crate::duration::after;
use crate::host::{HostError, WorkflowHost};
use crate::journal::{
    CallKind, CallOutcome, CallRecord, ClockKey, ClockRead, ClockSource, JournalStore,
    MetadataChange, MetadataField, MetadataUpdate, Retrying, Settled, Timer, TimerTarget,
    VersionSource,
};
use crate::js::{
    CallSpec, EngineError, Event, HostCall, JsError, JsRun, Request, RunObserver, Thrown,
};
use crate::live::{Interrupt, LiveRuns};
use crate::load::PinnedModules;
use crate::queues::{
    merge_wake, release_pool_place, release_run_concurrency, release_run_pools,
    remove_run_call_timers, try_acquire_concurrency, try_acquire_pool,
};
use crate::run::{NewRun, Run, RunEnd, RunId, RunOutcome, RunState};
use crate::triggers::TriggerError;
use crate::version::VersionHash;
use crate::writes::{StepWrite, apply, started, written_entry};

/// Runs Workflows on a [`WorkflowHost`].
pub struct Engine<H> {
    pub(crate) host: Rc<H>,
    pub(crate) live: Rc<LiveRuns>,
}

/// Why the engine couldn't start, drive or change a Run. An error in a workflow isn't one of these: it
/// pauses the Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError<E> {
    /// The database failed. The Run stays as its last commit left it.
    Journal(E),
    /// The newest set of Workflows has none with this name.
    UnknownWorkflow(String),
    /// There is no Run with this id.
    UnknownRun(RunId),
    /// The journal has no source for the Run's version.
    UnknownVersion(VersionHash),
    /// The Run is over.
    Finished(RunState),
    /// The Run isn't over, but this can't be done to one in its state.
    WrongState(RunState),
    /// The Run can't be cancelled any more: its body has ended like this, and its `onEnd` is at
    /// work.
    Ending(RunOutcome),
    /// The Run has a live context already.
    Live(RunId),
    /// A Workflow declared or kept a Trigger rule that could not be parsed or evaluated.
    InvalidTrigger {
        /// The Workflow's name.
        workflow: String,
        /// The Trigger's index in the Workflow's `triggers`.
        index: u32,
        /// Why the Trigger could not be parsed or evaluated.
        error: TriggerError,
    },
}

impl<E: fmt::Display> fmt::Display for RunError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Journal(err) => write!(f, "the workflow journal failed: {err}"),
            Self::UnknownWorkflow(name) => write!(f, "there is no workflow named '{name}'"),
            Self::UnknownRun(id) => write!(f, "there is no Run '{id}'"),
            Self::UnknownVersion(version) => {
                write!(f, "the source of workflow version {version} is missing")
            }
            Self::Finished(state) => write!(f, "the Run is over: {state:?}"),
            Self::WrongState(state) => write!(f, "that can't be done to a Run that is {state:?}"),
            Self::Ending(outcome) => {
                write!(
                    f,
                    "the Run's body has ended as {outcome:?}, and its onEnd is at work"
                )
            }
            Self::Live(id) => write!(f, "Run '{id}' is running already"),
            Self::InvalidTrigger {
                workflow,
                index,
                error,
            } => write!(
                f,
                "invalid trigger #{index} on workflow '{workflow}': {error}"
            ),
        }
    }
}

impl<E: Error + 'static> Error for RunError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Journal(err) => Some(err),
            Self::InvalidTrigger { error, .. } => Some(error),
            _ => None,
        }
    }
}

impl<H: WorkflowHost + 'static> Engine<H> {
    /// Creates an engine with no live Runs.
    pub fn new(host: Rc<H>) -> Self {
        Self {
            host,
            live: Rc::default(),
        }
    }

    /// Runs an unfinished Run until it finishes, pauses or is held, and returns the state it is then
    /// in.
    ///
    /// The future holds the Run's live JavaScript context, which stays in place between durable
    /// calls. Dropping the future drops the context. Driving the Run again then replays it from the
    /// top: a durable call that has a result returns it, and one that was cut off runs again. The
    /// same happens to a Run that is paused or held, or that moves to another version.
    ///
    /// Once the body has ended, it never runs again. `onEnd` runs in a context of its own, so it
    /// never sees what the body left in the module's variables, whether or not Steady restarted.
    ///
    /// If another transaction takes the Run out of [`RunState::Running`], this records nothing more
    /// and returns the new state at the Run's next write.
    ///
    /// Driving a Run that is live already fails with [`RunError::Live`], and has the drive that is
    /// at work look at the Run again. So whoever drives a Run after each
    /// [`WorkflowHost::wake`] loses nothing, even if another engine changed the Run.
    pub async fn drive(&self, id: &RunId) -> Result<RunState, RunError<H::JournalError>> {
        let Some(claim) = LiveRuns::claim(&self.live, id) else {
            self.live.interrupt(id);
            return Err(RunError::Live(id.clone()));
        };
        let mut first = true;
        loop {
            let now = self.host.now();
            let begun = self
                .host
                .transact({
                    let id = id.clone();
                    move |tx| Loaded::begin(tx, id, now, first)
                })
                .await
                .map_err(RunError::Journal)??;
            let loaded = match begun {
                Begun::Ready(loaded) => *loaded,
                Begun::Moved(state) => return Ok(state),
            };
            first = false;

            let source = loaded.source.clone();
            let live = Rc::clone(&self.live);
            let interrupt = Rc::clone(&claim.interrupt);
            let mut drive = Drive::new(Rc::clone(&self.host), live, interrupt, loaded);
            let ended = match drive.execute(source).await {
                Err(Halt::Failed(error)) => drive.pause(*error).await,
                ended => ended,
            };
            match ended {
                // Someone may have changed the Run after its last commit here. There is no await
                // between this and the end of the claim, so whoever comes later can drive it.
                Ok(_) | Err(Halt::Moved(_)) if claim.interrupt.take() => {}
                Ok(state) | Err(Halt::Moved(state)) => return Ok(state),
                Err(Halt::Reload) => {}
                Err(Halt::Broken(error)) => return Err(error),
                Err(Halt::Failed(_)) => unreachable!("a pause runs no code"),
            }
        }
    }
}

/// What a Run needs from the journal to run its body, or its `onEnd` once the body has ended.
struct Loaded {
    run: Run,
    source: VersionSource,
    /// The calls of the part that runs.
    calls: Vec<CallRecord>,
    /// The names of the body's calls, for `onEnd`.
    names_of_body: Vec<String>,
    next_order: u64,
    clock: Vec<ClockRead>,
    metadata: Vec<MetadataUpdate>,
}

enum Begun {
    Ready(Box<Loaded>),
    /// Someone changed its state since it was last loaded.
    Moved(RunState),
}

impl Loaded {
    /// The `first` load of a drive has any unfinished Run go on, whatever stopped it. Later ones
    /// leave a Run alone that isn't [`RunState::Running`] any more.
    fn begin<S: JournalStore>(
        tx: &mut S,
        id: RunId,
        now: i64,
        first: bool,
    ) -> Result<Result<Begun, RunError<S::Error>>, S::Error> {
        let Some(mut run) = tx.run(&id)? else {
            return Ok(Err(RunError::UnknownRun(id)));
        };
        if !first && !matches!(run.state, RunState::Running | RunState::Waiting) {
            return Ok(Ok(Begun::Moved(run.state)));
        }
        if run.state.is_finished() {
            return Ok(Err(RunError::Finished(run.state)));
        }
        // It replays from the top anyway.
        let mut changed = false;
        if let Some(newer) = run.upgrade_to.take() {
            run.version = newer;
            changed = true;
        }
        let Some(source) = tx.version(&run.version)? else {
            return Ok(Err(RunError::UnknownVersion(run.version)));
        };
        if run.state != RunState::Waiting || run.end.is_some() {
            mark_running(tx, &mut run)?;
            run.started_at.get_or_insert(now);
            changed = true;
        }
        if changed {
            tx.put_run(&run)?;
        }

        let on_end = run.end.is_some();
        let calls = tx.calls(&id)?;
        let next_order = calls
            .iter()
            .filter_map(max_order)
            .max()
            .map_or(0, |n| n + 1);
        let (calls, others): (Vec<_>, Vec<_>) =
            calls.into_iter().partition(|call| call.on_end == on_end);
        Ok(Ok(Begun::Ready(Box::new(Self {
            calls,
            names_of_body: others.into_iter().map(|call| call.name).collect(),
            next_order,
            clock: tx.clock_reads(&id)?,
            metadata: tx.metadata_updates(&id)?,
            run,
            source,
        }))))
    }
}

fn order(call: &CallRecord) -> Option<u64> {
    call.settled.as_ref().map(|settled| settled.order)
}

fn max_order(call: &CallRecord) -> Option<u64> {
    match (call.entered_order, order(call)) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Whether a call threw. `step.try` never does.
fn is_failure(call: &CallRecord) -> bool {
    call.kind != CallKind::StepTry && (failed(call, true) || failed(call, false))
}

/// Whether a call ended with a failure that a replay runs again (`retry`) or throws again.
fn failed(call: &CallRecord, retry: bool) -> bool {
    call.settled.as_ref().is_some_and(|settled| {
        matches!(settled.outcome, CallOutcome::Failed { retry: again, .. } if again == retry)
    })
}

/// Why a Run stopped before its end.
enum Halt<E> {
    /// Its code threw, or it couldn't go on for another reason that pauses it.
    Failed(Box<Thrown>),
    /// Someone else changed its state.
    Moved(RunState),
    /// It goes on from the journal: its body has ended, it was cancelled, or it moves to another
    /// version.
    Reload,
    /// The engine can't go on.
    Broken(RunError<E>),
}

impl<E> From<EngineError> for Halt<E> {
    fn from(err: EngineError) -> Self {
        Self::Failed(Box::new(JsError::from(err).into()))
    }
}

type AnswerFuture<E> = Pin<Box<dyn Future<Output = Result<Answer, CallFailure<E>>>>>;

type WaitFuture<E> = Pin<Box<dyn Future<Output = Waited<E>>>>;

/// The end of something the Run waits for.
enum Waited<E> {
    HostCall {
        id: u32,
        /// The Step that made it.
        step: Option<String>,
        result: Result<Answer, CallFailure<E>>,
    },
    /// The time has come for a Step's next attempt.
    Backoff { step: String },
    /// A durable `sleep` timer has elapsed.
    Sleep { name: String },
}

enum CallFailure<E> {
    /// The workflow gets this one.
    Host(HostError),
    /// The database failed.
    Journal(E),
}

/// What a host call came to, before the Run's own state is taken into account.
enum Answer {
    Value(Option<Value>),
    /// The Run to start, unless there is an `existing` one with its key.
    Start {
        existing: Option<RunId>,
        run: Box<Run>,
        target: Box<NewestWorkflow>,
    },
    /// The Run to cancel, unless it is over.
    Cancel {
        run: Option<RunId>,
        reason: String,
    },
}

/// Something that ends the wait of a Run.
enum Wake<E> {
    Waited(Waited<E>),
    /// The Run may have been cancelled.
    Interrupted,
    /// There is nothing to wait for.
    Nothing,
}

type CodeResult = Result<Option<Value>, Thrown>;

/// How the body or `onEnd` ended.
enum Ended {
    Returned(Option<Value>),
    Threw(Thrown),
    /// The body called `stop` or `skip`.
    Stopped(RunEnd),
}

/// The next journaled event to hand back to the code during replay.
enum Recorded {
    Call(String, CallOutcome),
    PoolStart(String),
    PoolEnd(String),
}

/// A durable call the code made, with the enclosing `within` Pools active at the call site.
struct Made {
    spec: CallSpec,
    pools: Vec<String>,
}

/// Outcome of one transaction trying to acquire a Workflow's `concurrency` slot.
enum ConcurrencyStep {
    Acquired {
        next_state: RunState,
        wake: Vec<RunId>,
    },
    Waiting,
    Upgrade,
}

/// Outcome of one transaction starting or queuing a `within` Pool call.
enum PoolStart {
    Upgrade,
    Acquired { wake: Vec<RunId> },
    Waiting,
}

/// Replay key for a metadata update made outside a Step.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct MetadataKey {
    field: MetadataField,
    on_end: bool,
    after: Option<String>,
    ordinal: u32,
}

/// Tracks sequence numbers and replay deduplication for Run metadata updates.
struct MetadataState {
    next_seq: u64,
    recorded: BTreeMap<MetadataKey, MetadataChange>,
    ordinals: BTreeMap<(MetadataField, Option<String>), u32>,
}

impl MetadataState {
    fn from_journal(updates: Vec<MetadataUpdate>) -> Self {
        let next_seq = updates
            .iter()
            .map(|update| update.sequence)
            .max()
            .map_or(0, |seq| seq + 1);
        let mut recorded = BTreeMap::new();
        for update in updates {
            if update.step.is_none() {
                recorded.insert(
                    MetadataKey {
                        field: update.change.field(),
                        on_end: update.on_end,
                        after: update.after,
                        ordinal: update.ordinal,
                    },
                    update.change,
                );
            }
        }
        Self {
            next_seq,
            recorded,
            ordinals: BTreeMap::new(),
        }
    }

    fn next_outside_step(
        &mut self,
        on_end: bool,
        after: Option<String>,
        change: &MetadataChange,
    ) -> Option<MetadataKey> {
        let field = change.field();
        let entry = self.ordinals.entry((field, after.clone())).or_default();
        let ordinal = *entry;
        *entry += 1;
        let key = MetadataKey {
            field,
            on_end,
            after,
            ordinal,
        };
        if self.recorded.get(&key) == Some(change) {
            return None;
        }
        Some(key)
    }
}

/// One run of a Run's body or of its `onEnd`, from the top to where it stops.
struct Drive<H: WorkflowHost> {
    host: Rc<H>,
    live: Rc<LiveRuns>,
    interrupt: Rc<Interrupt>,
    /// The Run as it was loaded, with its state kept in sync with commits made here.
    run: Run,
    names_of_body: Vec<String>,
    /// The Workflow's own `resumeAfter`.
    resume_after: Option<Vec<Duration>>,
    recorder: Rc<Recorder<H>>,
    /// Every durable call in the journal that this part of the Run made.
    records: BTreeMap<String, CallRecord>,
    next_order: u64,
    /// Every durable call the code made.
    made: BTreeMap<String, Made>,
    /// Those that haven't started or been answered, in order.
    called: VecDeque<String>,
    /// The Steps whose functions run.
    running: BTreeSet<String>,
    /// The Steps whose functions ended, in that order, until their host calls have ended, too.
    ending: Vec<(String, CodeResult)>,
    /// The Steps that wait for their next attempt.
    backing_off: BTreeSet<String>,
    /// The durable `sleep` calls currently waiting on timers.
    sleeping: BTreeSet<String>,
    /// The named Pools this Run is waiting to acquire, with their caller-supplied limits.
    waiting_pools: BTreeMap<String, u32>,
    /// Subset of `waiting_pools` whose `fn` is already running (promoted from `replaying_pools`
    /// because an inner call needs to execute live), so acquiring must not call `StartPool` again.
    reacquiring_pools: BTreeSet<String>,
    /// The named Pools this Run currently holds while their `fn` runs.
    in_pools: BTreeSet<String>,
    /// Already-settled `within` calls whose `fn` is replaying without acquiring the Pool.
    replaying_pools: BTreeSet<String>,
    /// Live `within` calls whose `fn` ended and need to release their Pool and settle.
    pool_ending: Vec<(String, Option<Thrown>)>,
    /// Replaying `within` calls whose `fn` ended and await their journaled `order`.
    replayed_pool_ends: Vec<String>,
    /// Journaled metadata state for `title()`, `tags()`, and `subject()`.
    metadata: MetadataState,
    /// The host calls that haven't ended, and the timers of the Steps that back off.
    waits: FuturesUnordered<WaitFuture<H::JournalError>>,
    /// How many host calls haven't ended.
    open_host_calls: usize,
    /// How many of them each Step waits for.
    host_calls_of: BTreeMap<String, usize>,
    /// What each running Step changed outside the Run.
    writes: BTreeMap<String, Vec<StepWrite>>,
    /// Whether the Run moves to another version. No call starts any more.
    upgrading: bool,
    /// The calls that got a result in this drive, so that the Run got further.
    finished: BTreeSet<String>,
    /// The calls whose failures the last pause marked to run again.
    retried: BTreeSet<String>,
    /// The calls that failed while others that the code had made were still open.
    failed_beside_others: BTreeSet<String>,
}

impl<H: WorkflowHost + 'static> Drive<H> {
    fn new(host: Rc<H>, live: Rc<LiveRuns>, interrupt: Rc<Interrupt>, loaded: Loaded) -> Self {
        let on_end = loaded.run.end.is_some();
        let calls = loaded.calls;
        let metadata = MetadataState::from_journal(loaded.metadata);
        Self {
            recorder: Rc::new(Recorder::new(Rc::clone(&host), loaded.clock, on_end)),
            host,
            live,
            interrupt,
            run: loaded.run,
            names_of_body: loaded.names_of_body,
            resume_after: None,
            retried: calls
                .iter()
                .filter(|call| failed(call, true))
                .map(|call| call.name.clone())
                .collect(),
            records: calls
                .into_iter()
                .map(|call| (call.name.clone(), call))
                .collect(),
            next_order: loaded.next_order,
            made: BTreeMap::new(),
            called: VecDeque::new(),
            running: BTreeSet::new(),
            ending: Vec::new(),
            backing_off: BTreeSet::new(),
            sleeping: BTreeSet::new(),
            waiting_pools: BTreeMap::new(),
            reacquiring_pools: BTreeSet::new(),
            in_pools: BTreeSet::new(),
            replaying_pools: BTreeSet::new(),
            pool_ending: Vec::new(),
            replayed_pool_ends: Vec::new(),
            metadata,
            waits: FuturesUnordered::new(),
            open_host_calls: 0,
            host_calls_of: BTreeMap::new(),
            writes: BTreeMap::new(),
            upgrading: false,
            finished: BTreeSet::new(),
            failed_beside_others: BTreeSet::new(),
        }
    }

    /// Runs the body, or `onEnd` once the body has ended, and returns the state of the finished Run.
    async fn execute(&mut self, source: VersionSource) -> Result<RunState, Halt<H::JournalError>> {
        let modules = Rc::new(RefCell::new(PinnedModules::new(source.sources)));
        let observer: Rc<dyn RunObserver> = self.recorder.clone();
        let js = JsRun::open(&source.entry_path, &self.run.workflow, modules, observer).await;
        if let Ok(js) = &js {
            self.resume_after.clone_from(&js.resume_after);
        }

        // A source that doesn't open is no reason to leave the agents at work.
        if self.run.stop_agents {
            self.host.stop_agents(&self.run.id).await.map_err(|err| {
                let error = format!("the Run's agents couldn't be stopped: {err}");
                Halt::Failed(Box::new(JsError::without_stack(error).into()))
            })?;
            self.commit(|tx, run| {
                run.stop_agents = false;
                tx.put_run(run)
            })
            .await?;
        }

        let js = js?;
        let (payload, id) = (self.run.payload.clone(), self.run.id.clone());
        let needs_slot = self.run.end.is_none() || js.has_on_end;
        if needs_slot {
            if let Some(limit) = js.concurrency {
                self.acquire_concurrency(limit).await?;
            } else {
                self.release_unused_concurrency().await?;
            }
        }
        let Some(end) = self.run.end.clone() else {
            let key = self.run.key.clone();
            let start = Event::StartBody { payload, id, key };
            let (end, result) = match self.run_code(&js, start).await? {
                Ended::Returned(result) => {
                    let end = RunEnd {
                        outcome: RunOutcome::Completed,
                        reason: None,
                    };
                    (end, result)
                }
                Ended::Stopped(end) => (end, None),
                Ended::Threw(thrown) => return Err(Halt::Failed(Box::new(thrown))),
            };
            return self.end_body(end, result, js.has_on_end).await;
        };
        if js.has_on_end {
            let start = Event::StartOnEnd {
                payload,
                id,
                end,
                names_of_body: std::mem::take(&mut self.names_of_body),
            };
            if let Ended::Threw(thrown) = self.run_code(&js, start).await? {
                return Err(Halt::Failed(Box::new(thrown)));
            }
        }
        let now = self.host.now();
        let (state, wake) = self
            .commit(move |tx, run| {
                let wake = finish_run(tx, run, now)?;
                tx.put_run(run)?;
                Ok((run.state, wake))
            })
            .await?;
        self.wake(&wake);
        Ok(state)
    }

    /// Waits for a slot in the Workflow's `concurrency` cap in FIFO order before running code.
    async fn acquire_concurrency(&mut self, limit: u32) -> Result<(), Halt<H::JournalError>> {
        loop {
            let now = self.host.now();
            let step = self
                .commit(move |tx, run| {
                    if run.upgrade_to.is_some() {
                        return Ok(ConcurrencyStep::Upgrade);
                    }
                    let outcome = try_acquire_concurrency(tx, &run.workflow, &run.id, limit)?;
                    if outcome.acquired {
                        if !outcome.was_held || run.started_at.is_none() {
                            run.state = RunState::Running;
                            run.started_at.get_or_insert(now);
                            tx.put_run(run)?;
                        }
                        Ok(ConcurrencyStep::Acquired {
                            next_state: run.state,
                            wake: outcome.wake,
                        })
                    } else {
                        if run.state != RunState::Waiting {
                            run.state = RunState::Waiting;
                            tx.put_run(run)?;
                        }
                        Ok(ConcurrencyStep::Waiting)
                    }
                })
                .await?;
            match step {
                ConcurrencyStep::Upgrade => return Err(Halt::Reload),
                ConcurrencyStep::Acquired { next_state, wake } => {
                    self.run.state = next_state;
                    self.wake(&wake);
                    return Ok(());
                }
                ConcurrencyStep::Waiting => {
                    self.run.state = RunState::Waiting;
                    poll_fn(|cx| self.interrupt.poll(cx)).await;
                }
            }
        }
    }

    /// Releases any concurrency slot left over from an earlier version that had a `concurrency` cap.
    async fn release_unused_concurrency(&mut self) -> Result<(), Halt<H::JournalError>> {
        let now = self.host.now();
        let wake = self
            .commit(move |tx, run| {
                let wake = release_run_concurrency(tx, &run.workflow, &run.id, false)?;
                if run.state != RunState::Running || run.started_at.is_none() {
                    run.state = RunState::Running;
                    run.started_at.get_or_insert(now);
                    tx.put_run(run)?;
                }
                Ok(wake)
            })
            .await?;
        self.run.state = RunState::Running;
        self.wake(&wake);
        Ok(())
    }

    /// Records that the body is over. The Run then goes on with `onEnd`, if there is one.
    async fn end_body(
        &mut self,
        end: RunEnd,
        result: Option<Value>,
        has_on_end: bool,
    ) -> Result<RunState, Halt<H::JournalError>> {
        let now = self.host.now();
        let (state, wake) = self
            .commit(move |tx, run| {
                remove_run_call_timers(tx, &run.id, true)?;
                let mut wake = release_run_pools(tx, &run.id)?;
                run.end = Some(end);
                run.result = result;
                run.resumes = 0;
                if has_on_end {
                    run.state = RunState::Running;
                } else {
                    merge_wake(&mut wake, finish_run(tx, run, now)?);
                }
                tx.put_run(run)?;
                Ok((run.state, wake))
            })
            .await?;
        self.run.state = state;
        self.wake(&wake);
        if has_on_end {
            Err(Halt::Reload)
        } else {
            Ok(state)
        }
    }

    /// Runs the body or `onEnd` to its end, with every durable call it made.
    ///
    /// Each pass hands the code one thing and lets it come to rest. What a pass picks depends only
    /// on the code and the journal for as long as the journal has results, so a replay takes the
    /// same path as the first run.
    async fn run_code(
        &mut self,
        js: &JsRun<PinnedModules>,
        start: Event,
    ) -> Result<Ended, Halt<H::JournalError>> {
        let mut inbox = VecDeque::from(js.deliver(start).await?);
        let mut ended: Option<Ended> = None;
        loop {
            if let Some(request) = inbox.pop_front() {
                match request {
                    Request::Call { name, spec, pools } => self.note_call(name, spec, pools),
                    Request::HostCall { id, step, call } => self.call_host(id, step, call).await?,
                    Request::SetMetadata {
                        id,
                        step,
                        after,
                        change,
                    } => {
                        let closed = matches!(ended, Some(Ended::Threw(_) | Ended::Stopped(_)));
                        if !closed {
                            inbox.extend(self.set_metadata(js, id, step, after, change).await?);
                        }
                    }
                    Request::StepEnded { name, result } => self.ending.push((name, result)),
                    Request::PoolEnded { name, error } => {
                        if self.replaying_pools.contains(&name) {
                            self.replayed_pool_ends.push(name);
                        } else if self.in_pools.contains(&name) {
                            self.pool_ending.push((name, error));
                        }
                    }
                    Request::EndBody(end) => {
                        if !matches!(ended, Some(Ended::Threw(_) | Ended::Stopped(_))) {
                            ended = Some(Ended::Stopped(end));
                        }
                    }
                    Request::CodeEnded(outcome) => {
                        // `stop` ends the body with an error that only cuts its code short.
                        if !matches!(ended, Some(Ended::Stopped(_))) {
                            ended = Some(match outcome {
                                Ok(value) => Ended::Returned(value),
                                Err(thrown) => Ended::Threw(thrown),
                            });
                        }
                    }
                }
                continue;
            }

            // Nothing in the code can go on after that.
            let closed = matches!(ended, Some(Ended::Threw(_) | Ended::Stopped(_)));
            if !closed {
                // A result from the journal may end the code, so the calls to retry start first.
                if !self.upgrading
                    && let Some(name) = self.next_retry()
                {
                    inbox.extend(self.start_call(js, name).await?);
                    continue;
                }
                // Replay settled calls and `within` Pool entries/exits in exact journal order.
                if let Some(recorded) = self.next_recorded() {
                    match recorded {
                        Recorded::Call(name, outcome) => {
                            inbox.extend(self.settle(js, name, outcome).await?);
                        }
                        Recorded::PoolStart(name) => {
                            self.replaying_pools.insert(name.clone());
                            inbox.extend(js.deliver(Event::StartPool { name }).await?);
                        }
                        Recorded::PoolEnd(name) => {
                            self.replaying_pools.remove(&name);
                            inbox.extend(js.deliver(Event::FinishPool { name }).await?);
                        }
                    }
                    continue;
                }
            }

            if let Some((name, result)) = self.next_ended_step(js).await? {
                inbox.extend(self.end_attempt(js, name, result, closed).await?);
                continue;
            }
            if !closed && !self.pool_ending.is_empty() {
                let (name, error) = self.pool_ending.remove(0);
                inbox.extend(self.end_pool(js, name, error).await?);
                continue;
            }

            // What runs still finishes, whether or not the code waited for it. A Step that has no
            // host call open by now waits for something that won't come.
            if (closed || self.upgrading) && self.open_host_calls == 0 {
                match ended {
                    Some(end @ Ended::Stopped(_)) => return Ok(end),
                    Some(end @ Ended::Threw(_)) if !self.upgrading => return Ok(end),
                    _ => return Err(Halt::Reload),
                }
            }
            if !closed && !self.upgrading {
                if let Some(name) = self.next_runnable_call() {
                    inbox.extend(self.start_call(js, name).await?);
                    continue;
                }
                let at_rest = self.running.is_empty()
                    && self.waits.is_empty()
                    && self.waiting_pools.is_empty()
                    && self.in_pools.is_empty()
                    && self.replaying_pools.is_empty()
                    && self.pool_ending.is_empty()
                    && self.replayed_pool_ends.is_empty();
                if at_rest && let Some(Ended::Returned(value)) = &ended {
                    inbox.extend(js.end_with_unhandled().await?);
                    if inbox.is_empty() {
                        return Ok(Ended::Returned(value.clone()));
                    }
                    continue;
                }
            }

            if !closed
                && !self.upgrading
                && self.only_waiting()
                && self.run.state != RunState::Waiting
            {
                self.commit(|tx, run| {
                    run.state = RunState::Waiting;
                    tx.put_run(run)
                })
                .await?;
                self.run.state = RunState::Waiting;
            }

            match self.next_wake().await {
                Wake::Waited(Waited::HostCall { id, step, result }) => {
                    self.open_host_calls -= 1;
                    if let Some(step) = &step {
                        *self.host_calls_of.entry(step.clone()).or_default() -= 1;
                    }
                    let result = match result {
                        Ok(answer) => self.take_answer(step, answer).await?,
                        Err(CallFailure::Host(err)) => Err(err.message),
                        Err(CallFailure::Journal(err)) => {
                            return Err(Halt::Broken(RunError::Journal(err)));
                        }
                    };
                    inbox.extend(js.deliver(Event::SettleHostCall { id, result }).await?);
                }
                Wake::Waited(Waited::Backoff { step }) => {
                    if !closed && !self.upgrading {
                        self.backing_off.remove(&step);
                        inbox.extend(self.start_attempt(js, step).await?);
                    }
                }
                Wake::Waited(Waited::Sleep { name }) => {
                    self.sleeping.remove(&name);
                    if !closed && !self.upgrading {
                        inbox.extend(self.finish_sleep(js, name).await?);
                    }
                }
                // The Run's state is checked with every commit, and waiting Pools may now be free.
                Wake::Interrupted => {
                    if !closed && !self.upgrading && !self.waiting_pools.is_empty() {
                        inbox.extend(self.poll_waiting_pools(js).await?);
                    } else {
                        self.commit(|_, _| Ok(())).await?;
                    }
                }
                Wake::Nothing => {
                    // An error that got lost says more than that the code is stuck.
                    inbox.extend(js.end_with_unhandled().await?);
                    if inbox.is_empty() {
                        let stuck = "the workflow waits for a promise that nothing can settle";
                        return Err(Halt::Failed(Box::new(JsError::without_stack(stuck).into())));
                    }
                }
            }
        }
    }

    async fn next_wake(&mut self) -> Wake<H::JournalError> {
        poll_fn(|cx| {
            if self.interrupt.poll(cx).is_ready() {
                return Poll::Ready(Wake::Interrupted);
            }
            match self.waits.poll_next_unpin(cx) {
                Poll::Ready(Some(waited)) => Poll::Ready(Wake::Waited(waited)),
                Poll::Ready(None) if !self.waiting_pools.is_empty() => Poll::Pending,
                Poll::Ready(None) => Poll::Ready(Wake::Nothing),
                Poll::Pending => Poll::Pending,
            }
        })
        .await
    }

    fn has_active_work(&self) -> bool {
        !self.running.is_empty()
            || !self.backing_off.is_empty()
            || self.open_host_calls != 0
            || !self.ending.is_empty()
            || !self.pool_ending.is_empty()
            || !self.replayed_pool_ends.is_empty()
            || self
                .called
                .iter()
                .any(|name| !self.is_blocked_by_waiting_pool(name))
    }

    fn only_waiting(&self) -> bool {
        !self.has_active_work() && (!self.sleeping.is_empty() || !self.waiting_pools.is_empty())
    }

    fn has_other_open_calls(&self) -> bool {
        !self.called.is_empty()
            || !self.running.is_empty()
            || !self.backing_off.is_empty()
            || !self.sleeping.is_empty()
            || !self.waiting_pools.is_empty()
            || !self.in_pools.is_empty()
    }

    fn is_blocked_by_waiting_pool(&self, name: &str) -> bool {
        self.made.get(name).is_some_and(|made| {
            made.pools
                .iter()
                .any(|pool| self.waiting_pools.contains_key(pool))
        })
    }

    fn note_call(&mut self, name: String, spec: CallSpec, pools: Vec<String>) {
        // What a recorded failure means is up to the source that runs now.
        if let Some(record) = self.records.get_mut(&name) {
            record.kind = spec.kind();
        }
        self.made.insert(name.clone(), Made { spec, pools });
        self.called.push_back(name);
    }

    /// Starts a durable call according to its kind, first re-acquiring any enclosing `within` Pool
    /// that was only replaying (for example after `resume_latest` added a new call or a `late_step`
    /// inside `within` is retrying).
    async fn start_call(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let enclosing = self.made[&name]
            .pools
            .iter()
            .find(|pool| self.replaying_pools.contains(*pool))
            .cloned();
        if let Some(pool) = enclosing {
            self.called.push_front(name);
            self.reacquire_replaying_pool(pool).await?;
            return Ok(Vec::new());
        }
        match self.made[&name].spec {
            CallSpec::Step { .. } | CallSpec::StepTry { .. } => self.start_step(js, name).await,
            CallSpec::Sleep { duration } => self.start_sleep(js, name, duration).await,
            CallSpec::Pool { limit } => self.start_pool(js, name, limit).await,
        }
    }

    /// Promotes an already-settled `within` Pool that was replaying into a live Pool acquisition
    /// because an inner call needs to execute live while holding it.
    async fn reacquire_replaying_pool(
        &mut self,
        pool: String,
    ) -> Result<(), Halt<H::JournalError>> {
        let CallSpec::Pool { limit } = self.made[&pool].spec else {
            return Ok(());
        };
        let now = self.host.now();
        let next_order = self.next_order;
        let mut record = self.records[&pool].clone();
        record.settled = None;
        let enter_waiting = !self.has_active_work();
        let mut journaled = record.clone();
        let step = self
            .commit(move |tx, run| {
                if run.upgrade_to.is_some() {
                    return Ok(PoolStart::Upgrade);
                }
                let outcome =
                    try_acquire_pool(tx, &journaled.name, &run.id, &journaled.name, limit)?;
                if outcome.acquired {
                    journaled.entered_order = Some(next_order);
                    tx.put_call(&run.id, &journaled)?;
                    if run.state != RunState::Running || run.started_at.is_none() {
                        run.state = RunState::Running;
                        run.started_at.get_or_insert(now);
                        tx.put_run(run)?;
                    }
                    Ok(PoolStart::Acquired { wake: outcome.wake })
                } else {
                    tx.put_call(&run.id, &journaled)?;
                    if enter_waiting && run.state != RunState::Waiting {
                        run.state = RunState::Waiting;
                        tx.put_run(run)?;
                    }
                    Ok(PoolStart::Waiting)
                }
            })
            .await?;
        match step {
            PoolStart::Upgrade => {
                self.upgrading = true;
            }
            PoolStart::Acquired { wake } => {
                self.replaying_pools.remove(&pool);
                record.entered_order = Some(next_order);
                self.next_order += 1;
                self.records.insert(pool.clone(), record);
                self.in_pools.insert(pool);
                self.run.state = RunState::Running;
                self.wake(&wake);
            }
            PoolStart::Waiting => {
                self.replaying_pools.remove(&pool);
                self.records.insert(pool.clone(), record);
                self.waiting_pools.insert(pool.clone(), limit);
                self.reacquiring_pools.insert(pool);
                if enter_waiting {
                    self.run.state = RunState::Waiting;
                }
            }
        }
        Ok(())
    }

    /// Acquires (or queues for) a place in a named Pool for `within(pool, { limit }, fn)`.
    async fn start_pool(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
        limit: u32,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let now = self.host.now();
        let earlier = self
            .records
            .get(&name)
            .filter(|call| call.settled.is_none());
        let existing_entered = earlier.and_then(|call| call.entered_order);
        let mut record = CallRecord {
            name: name.clone(),
            kind: CallKind::Pool,
            on_end: self.run.end.is_some(),
            started_at: earlier.map_or(now, |call| call.started_at),
            due_at: None,
            entered_order: existing_entered,
            retrying: None,
            settled: None,
            console: ConsoleLog::default(),
        };
        let next_order = self.next_order;
        let enter_waiting = !self.has_active_work();
        let mut journaled = record.clone();
        let step = self
            .commit(move |tx, run| {
                if run.upgrade_to.is_some() {
                    return Ok(PoolStart::Upgrade);
                }
                let outcome =
                    try_acquire_pool(tx, &journaled.name, &run.id, &journaled.name, limit)?;
                if outcome.acquired {
                    journaled.entered_order.get_or_insert(next_order);
                    tx.put_call(&run.id, &journaled)?;
                    if run.state != RunState::Running || run.started_at.is_none() {
                        run.state = RunState::Running;
                        run.started_at.get_or_insert(now);
                        tx.put_run(run)?;
                    }
                    Ok(PoolStart::Acquired { wake: outcome.wake })
                } else {
                    tx.put_call(&run.id, &journaled)?;
                    if enter_waiting && run.state != RunState::Waiting {
                        run.state = RunState::Waiting;
                        tx.put_run(run)?;
                    }
                    Ok(PoolStart::Waiting)
                }
            })
            .await?;
        match step {
            PoolStart::Upgrade => {
                self.upgrading = true;
                self.called.push_front(name);
                Ok(Vec::new())
            }
            PoolStart::Acquired { wake } => {
                if record.entered_order.is_none() {
                    record.entered_order = Some(next_order);
                    self.next_order += 1;
                }
                self.records.insert(name.clone(), record);
                self.wake(&wake);
                self.run.state = RunState::Running;
                self.in_pools.insert(name.clone());
                Ok(js.deliver(Event::StartPool { name }).await?)
            }
            PoolStart::Waiting => {
                self.records.insert(name.clone(), record);
                if enter_waiting {
                    self.run.state = RunState::Waiting;
                }
                self.waiting_pools.insert(name, limit);
                Ok(Vec::new())
            }
        }
    }

    /// Retries acquiring every Pool this Run is currently queued in.
    async fn poll_waiting_pools(
        &mut self,
        js: &JsRun<PinnedModules>,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let waiting: Vec<(String, u32, CallRecord)> = self
            .waiting_pools
            .iter()
            .map(|(name, limit)| (name.clone(), *limit, self.records[name].clone()))
            .collect();
        let now = self.host.now();
        let mut next_order = self.next_order;
        let (acquired, new_next_order, wake) = self
            .commit(move |tx, run| {
                let mut acquired = Vec::new();
                let mut wake = Vec::new();
                for (pool, limit, mut record) in waiting {
                    let outcome = try_acquire_pool(tx, &pool, &run.id, &pool, limit)?;
                    if outcome.acquired {
                        if record.entered_order.is_none() {
                            record.entered_order = Some(next_order);
                            next_order += 1;
                        }
                        tx.put_call(&run.id, &record)?;
                        acquired.push((pool, record));
                        merge_wake(&mut wake, outcome.wake);
                    }
                }
                if !acquired.is_empty()
                    && (run.state != RunState::Running || run.started_at.is_none())
                {
                    run.state = RunState::Running;
                    run.started_at.get_or_insert(now);
                    tx.put_run(run)?;
                }
                Ok((acquired, next_order, wake))
            })
            .await?;
        self.next_order = new_next_order;
        self.wake(&wake);
        let mut requests = Vec::new();
        for (pool, record) in acquired {
            self.waiting_pools.remove(&pool);
            self.records.insert(pool.clone(), record);
            self.in_pools.insert(pool.clone());
            self.run.state = RunState::Running;
            if !self.reacquiring_pools.remove(&pool) {
                requests.extend(js.deliver(Event::StartPool { name: pool }).await?);
            }
        }
        Ok(requests)
    }

    /// Releases a Pool place and settles its `within` call once `fn` finishes.
    async fn end_pool(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
        error: Option<Thrown>,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        self.in_pools.remove(&name);
        let now = self.host.now();
        let done = error.is_none();
        let outcome = match error {
            None => CallOutcome::Done { value: None },
            Some(Thrown { error, calls, .. }) => CallOutcome::Failed {
                error,
                calls,
                retry: false,
            },
        };
        let mut record = self.records[&name].clone();
        record.settled = Some(Settled {
            order: self.next_order,
            at: now,
            outcome: outcome.clone(),
        });
        let journaled = record.clone();
        let wake = self
            .commit(move |tx, run| {
                let wake = release_pool_place(tx, &journaled.name, &run.id, &journaled.name)?;
                tx.put_call(&run.id, &journaled)?;
                if done && run.resumes != 0 {
                    run.resumes = 0;
                    tx.put_run(run)?;
                }
                Ok(wake)
            })
            .await?;
        self.next_order += 1;
        self.records.insert(name.clone(), record);
        if done {
            self.finished.insert(name.clone());
        } else if self.has_other_open_calls() {
            self.failed_beside_others.insert(name.clone());
        }
        self.wake(&wake);
        Ok(js.deliver(Event::FinishPool { name }).await?)
    }

    /// Starts or resumes a durable `sleep` call. If its timer has already elapsed (for example
    /// while Steady was down, or for a zero duration), it settles immediately.
    async fn start_sleep(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
        duration: Duration,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let now = self.host.now();
        let earlier = self
            .records
            .get(&name)
            .filter(|call| call.settled.is_none());
        let started_at = earlier.map_or(now, |call| call.started_at);
        let due_at = earlier
            .and_then(|call| call.due_at)
            .unwrap_or_else(|| after(now, duration));
        let record = CallRecord {
            name: name.clone(),
            kind: CallKind::Sleep,
            on_end: self.run.end.is_some(),
            started_at,
            due_at: Some(due_at),
            entered_order: None,
            retrying: None,
            settled: None,
            console: ConsoleLog::default(),
        };

        if due_at <= now {
            return self.settle_sleep_record(js, record, true).await;
        }

        let enter_waiting = !self.has_active_work();
        let journaled = record.clone();
        let may_start = self
            .commit(move |tx, run| {
                if run.upgrade_to.is_some() {
                    return Ok(false);
                }
                tx.put_call(&run.id, &journaled)?;
                tx.put_timer(&Timer {
                    target: TimerTarget::Call {
                        run: run.id.clone(),
                        call: journaled.name.clone(),
                    },
                    due_at,
                })?;
                if enter_waiting && run.state != RunState::Waiting {
                    run.state = RunState::Waiting;
                    tx.put_run(run)?;
                }
                Ok(true)
            })
            .await?;
        if !may_start {
            self.upgrading = true;
            self.called.push_front(name);
            return Ok(Vec::new());
        }
        if enter_waiting {
            self.run.state = RunState::Waiting;
        }
        self.records.insert(name.clone(), record);
        self.sleeping.insert(name.clone());
        let host = Rc::clone(&self.host);
        self.waits.push(Box::pin(async move {
            host.sleep_until(due_at).await;
            Waited::Sleep { name }
        }));
        Ok(Vec::new())
    }

    /// Settles a durable `sleep` whose timer has elapsed.
    async fn finish_sleep(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let record = self.records[&name].clone();
        self.settle_sleep_record(js, record, false).await
    }

    /// Commits a settled `sleep` record, clears its timer, and settles the call in JS.
    async fn settle_sleep_record(
        &mut self,
        js: &JsRun<PinnedModules>,
        mut record: CallRecord,
        check_upgrade: bool,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let now = self.host.now();
        let outcome = CallOutcome::Done { value: None };
        record.settled = Some(Settled {
            order: self.next_order,
            at: now,
            outcome: outcome.clone(),
        });
        let name = record.name.clone();
        let journaled = record.clone();
        let may_settle = self
            .commit(move |tx, run| {
                if check_upgrade && run.upgrade_to.is_some() {
                    return Ok(false);
                }
                tx.remove_timer(&TimerTarget::Call {
                    run: run.id.clone(),
                    call: journaled.name.clone(),
                })?;
                tx.put_call(&run.id, &journaled)?;
                if run.resumes != 0 || run.state != RunState::Running {
                    run.resumes = 0;
                    run.state = RunState::Running;
                    tx.put_run(run)?;
                }
                Ok(true)
            })
            .await?;
        if !may_settle {
            self.upgrading = true;
            self.called.push_front(name);
            return Ok(Vec::new());
        }
        self.run.state = RunState::Running;
        self.next_order += 1;
        self.records.insert(name.clone(), record);
        self.finished.insert(name.clone());
        self.settle(js, name, outcome).await
    }

    /// Runs a Step's function, once the wait after its last failed attempt is over.
    async fn start_step(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let retrying = self
            .records
            .get(&name)
            .filter(|call| call.settled.is_none())
            .and_then(|call| call.retrying.as_ref());
        if let Some(Retrying { next_at, .. }) = retrying
            && *next_at > self.host.now()
        {
            self.back_off(name, *next_at);
            return Ok(Vec::new());
        }
        self.start_attempt(js, name).await
    }

    /// Runs a Step's function, unless the Run moves to another version first.
    async fn start_attempt(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let earlier = self
            .records
            .get(&name)
            .filter(|call| call.settled.is_none());
        let record = CallRecord {
            kind: self.made[&name].spec.kind(),
            on_end: self.run.end.is_some(),
            started_at: self.host.now(),
            due_at: None,
            entered_order: None,
            retrying: earlier.and_then(|call| call.retrying.clone()),
            settled: None,
            console: earlier.map_or_else(ConsoleLog::default, |call| call.console.clone()),
            name: name.clone(),
        };
        let journaled = record.clone();
        let now = record.started_at;
        let may_start = self
            .commit(move |tx, run| {
                if run.upgrade_to.is_some() {
                    return Ok(false);
                }
                if run.state != RunState::Running || run.started_at.is_none() {
                    run.state = RunState::Running;
                    run.started_at.get_or_insert(now);
                    tx.put_run(run)?;
                }
                tx.put_call(&run.id, &journaled)?;
                Ok(true)
            })
            .await?;
        if !may_start {
            self.upgrading = true;
            self.called.push_front(name);
            return Ok(Vec::new());
        }
        self.run.state = RunState::Running;
        self.recorder.open_console(&name, &record.console);
        self.records.insert(name.clone(), record);
        self.running.insert(name.clone());
        Ok(js.deliver(Event::StartStep { name }).await?)
    }

    fn back_off(&mut self, step: String, until: i64) {
        self.backing_off.insert(step.clone());
        let host = Rc::clone(&self.host);
        self.waits.push(Box::pin(async move {
            host.sleep_until(until).await;
            Waited::Backoff { step }
        }));
    }

    /// Ends an attempt of a Step. If it failed and may try again, the Step backs off. Otherwise the
    /// code gets what came of it.
    async fn end_attempt(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
        result: CodeResult,
        closed: bool,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        self.running.remove(&name);
        let mut record = self.records[&name].clone();
        record.console = self.recorder.console(&name);
        let writes = self.writes.remove(&name).unwrap_or_default();

        let attempts = record.retrying.as_ref().map_or(0, |earlier| earlier.failed) + 1;
        let policy = self.made[&name]
            .spec
            .retry()
            .filter(|retry| attempts <= retry.times);
        if let (Err(thrown), Some(policy)) = (&result, policy) {
            let next_at = after(self.host.now(), policy.wait(attempts));
            record.retrying = Some(Retrying {
                failed: attempts,
                error: thrown.error.clone(),
                next_at,
            });
            self.records.insert(name.clone(), record.clone());
            self.commit(move |tx, run| tx.put_call(&run.id, &record))
                .await?;
            let requests = js
                .deliver(Event::GiveUpAttempt { name: name.clone() })
                .await?;
            self.back_off(name, next_at);
            return Ok(requests);
        }

        let done = result.is_ok();
        let outcome = match result {
            Ok(value) => CallOutcome::Done { value },
            Err(Thrown { error, calls, .. }) => CallOutcome::Failed {
                error,
                calls,
                // After the code ended, nothing in it can still handle this failure.
                retry: closed && record.kind != CallKind::StepTry,
            },
        };
        record.settled = Some(Settled {
            order: self.next_order,
            at: self.host.now(),
            outcome: outcome.clone(),
        });
        let further = done && !closed;
        let journaled = record.clone();
        let now = self.host.now();
        let ready = self
            .commit(move |tx, run| {
                // A failed Step changes nothing.
                let writes = if done { writes } else { Vec::new() };
                let Some(ready) = apply(tx, &run.id, writes, now)? else {
                    return Ok(None);
                };
                tx.put_call(&run.id, &journaled)?;
                if further && run.resumes != 0 {
                    run.resumes = 0;
                    tx.put_run(run)?;
                }
                Ok(Some(ready))
            })
            .await?;
        let Some(ready) = ready else {
            // It was given the id of a Run that never came to be, so its result can't be used.
            let mut requests = js
                .deliver(Event::GiveUpAttempt { name: name.clone() })
                .await?;
            requests.extend(self.start_attempt(js, name).await?);
            return Ok(requests);
        };
        self.next_order += 1;
        self.records.insert(name.clone(), record);
        if further {
            self.finished.insert(name.clone());
        }
        self.wake(&ready);
        self.settle(js, name, outcome).await
    }

    fn wake(&self, ready: &[RunId]) {
        for run in ready {
            self.live.interrupt(run);
            self.host.wake(run);
        }
    }

    /// Hands the code the end of a durable call.
    async fn settle(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
        outcome: CallOutcome,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        if self.has_other_open_calls() && matches!(outcome, CallOutcome::Failed { .. }) {
            self.failed_beside_others.insert(name.clone());
        }
        Ok(js.deliver(Event::SettleCall { name, outcome }).await?)
    }

    /// Takes the next call in `self.called` that isn't waiting on an enclosing Pool acquisition.
    fn next_runnable_call(&mut self) -> Option<String> {
        let index = self
            .called
            .iter()
            .position(|name| !self.is_blocked_by_waiting_pool(name))?;
        self.called.remove(index)
    }

    /// Takes the next call that the code made and that the last pause marked to run again.
    fn next_retry(&mut self) -> Option<String> {
        let index = self.called.iter().position(|name| {
            !self.is_blocked_by_waiting_pool(name)
                && self
                    .records
                    .get(name)
                    .is_some_and(|call| failed(call, true))
        })?;
        self.called.remove(index)
    }

    /// Takes the next journaled event to replay: settled calls, settled `within` Pool entries, and
    /// settled `within` Pool exits, ordered by their recorded sequence number so replay reproduces
    /// exact `after` keys and continuation order.
    fn next_recorded(&mut self) -> Option<Recorded> {
        enum Candidate {
            Call(usize, u64),
            PoolStart(usize, u64),
            PoolEnd(usize, u64),
        }
        impl Candidate {
            fn order(&self) -> u64 {
                match *self {
                    Self::Call(_, o) | Self::PoolStart(_, o) | Self::PoolEnd(_, o) => o,
                }
            }
        }

        let mut best: Option<Candidate> = None;
        let mut consider = |candidate: Candidate| {
            if best.as_ref().is_none_or(|b| candidate.order() < b.order()) {
                best = Some(candidate);
            }
        };

        for (index, name) in self.called.iter().enumerate() {
            let Some(call) = self.records.get(name).filter(|call| !failed(call, true)) else {
                continue;
            };
            let Some(settled) = call.settled.as_ref() else {
                continue;
            };
            if matches!(
                self.made.get(name).map(|m| m.spec),
                Some(CallSpec::Pool { .. })
            ) {
                consider(Candidate::PoolStart(
                    index,
                    call.entered_order.unwrap_or(settled.order),
                ));
            } else {
                consider(Candidate::Call(index, settled.order));
            }
        }
        for (index, name) in self.replayed_pool_ends.iter().enumerate() {
            if let Some(settled) = self.records.get(name).and_then(|c| c.settled.as_ref()) {
                consider(Candidate::PoolEnd(index, settled.order));
            }
        }

        match best? {
            Candidate::Call(index, _) => {
                let name = self.called.remove(index)?;
                let outcome = self.records[&name].settled.as_ref()?.outcome.clone();
                Some(Recorded::Call(name, outcome))
            }
            Candidate::PoolStart(index, _) => Some(Recorded::PoolStart(self.called.remove(index)?)),
            Candidate::PoolEnd(index, _) => {
                Some(Recorded::PoolEnd(self.replayed_pool_ends.remove(index)))
            }
        }
    }

    /// Takes a Step whose function and host calls have all ended. If its function returned, but
    /// something it set off failed and nothing handled that, the Step failed.
    async fn next_ended_step(
        &mut self,
        js: &JsRun<PinnedModules>,
    ) -> Result<Option<(String, CodeResult)>, Halt<H::JournalError>> {
        let ready = self
            .ending
            .iter()
            .position(|(name, _)| self.host_calls_of.get(name).is_none_or(|open| *open == 0));
        let Some(ready) = ready else {
            return Ok(None);
        };
        let (name, result) = self.ending.remove(ready);
        let result = match (result, js.take_unhandled_in(&name).await?) {
            (Ok(_), Some(lost)) => Err(lost),
            (result, _) => result,
        };
        Ok(Some((name, result)))
    }

    /// Applies and journals a `title()`, `tags()`, or `subject()` update immediately.
    ///
    /// Outside Steps, a replay of an already-journaled update with the same value is a no-op so
    /// replaying earlier code never overwrites a newer update made inside a finished Step.
    async fn set_metadata(
        &mut self,
        js: &JsRun<PinnedModules>,
        id: u32,
        step: Option<String>,
        after: Option<String>,
        change: MetadataChange,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let on_end = self.run.end.is_some();
        let key = if step.is_none() {
            let Some(key) = self
                .metadata
                .next_outside_step(on_end, after.clone(), &change)
            else {
                return Ok(js
                    .deliver(Event::SettleHostCall {
                        id,
                        result: Ok(None),
                    })
                    .await?);
            };
            Some(key)
        } else {
            None
        };

        let update = MetadataUpdate {
            sequence: self.metadata.next_seq,
            at: self.host.now(),
            on_end,
            step,
            after,
            ordinal: key.as_ref().map_or(0, |k| k.ordinal),
            change: change.clone(),
        };
        let journaled = update.clone();
        self.commit(move |tx, run| {
            journaled.change.apply_to(run);
            tx.put_run(run)?;
            tx.put_metadata_update(&run.id, &journaled)?;
            Ok(())
        })
        .await?;
        self.metadata.next_seq += 1;
        if let Some(key) = key {
            self.metadata.recorded.insert(key, change);
        }
        Ok(js
            .deliver(Event::SettleHostCall {
                id,
                result: Ok(None),
            })
            .await?)
    }

    async fn call_host(
        &mut self,
        id: u32,
        step: Option<String>,
        call: HostCall,
    ) -> Result<(), Halt<H::JournalError>> {
        if self.recorder.has_unsaved() {
            self.commit(|_, _| Ok(())).await?;
        }
        let answer = self.answer(step.as_deref(), call).await?;
        self.open_host_calls += 1;
        if let Some(step) = &step {
            *self.host_calls_of.entry(step.clone()).or_default() += 1;
        }
        self.waits.push(Box::pin(async move {
            let result = answer.await;
            Waited::HostCall { id, step, result }
        }));
        Ok(())
    }

    /// Starts to answer a host call. A read of the Store sees the changes that the Step made before.
    async fn answer(
        &mut self,
        step: Option<&str>,
        call: HostCall,
    ) -> Result<AnswerFuture<H::JournalError>, Halt<H::JournalError>> {
        let host = Rc::clone(&self.host);
        let refuse = |message: String| -> AnswerFuture<H::JournalError> {
            Box::pin(ready(Err(CallFailure::Host(HostError::new(message)))))
        };
        Ok(match call {
            HostCall::Exec(request) => Box::pin(async move {
                let output = host.exec(request).await.map_err(CallFailure::Host)?;
                let output = serde_json::to_value(output).expect("an exec result is plain data");
                Ok(Answer::Value(Some(output)))
            }),
            HostCall::ReadEntry { key } => {
                if let Some(written) = written_entry(self.writes_of(step), &key) {
                    return Ok(Box::pin(ready(Ok(Answer::Value(written)))));
                }
                Box::pin(async move {
                    let entry = host.transact(move |tx| tx.store_entry(&key)).await;
                    let entry = entry.map_err(CallFailure::Journal)?;
                    Ok(Answer::Value(entry.map(|entry| entry.value)))
                })
            }
            HostCall::SetEntry { key, value } => {
                self.write(step, StepWrite::SetEntry { key, value }).await?;
                Box::pin(ready(Ok(Answer::Value(None))))
            }
            HostCall::RemoveEntry { key } => {
                self.write(step, StepWrite::RemoveEntry { key }).await?;
                Box::pin(ready(Ok(Answer::Value(None))))
            }
            HostCall::Start {
                workflow,
                key,
                payload,
            } => {
                let folder = host.workflows();
                let Some(target) = newest_workflow(&folder, &workflow) else {
                    return Ok(refuse(format!("there is no workflow named '{workflow}'")));
                };
                let new = NewRun {
                    id: host.new_run_id(),
                    workflow,
                    key: Some(key),
                    payload,
                };
                let run = Box::new(new_run(new, &target.source, host.now()));
                Box::pin(async move {
                    let existing = run_with_key_of(&*host, &run).await;
                    Ok(Answer::Start {
                        existing: existing.map_err(CallFailure::Journal)?,
                        run,
                        target: Box::new(target),
                    })
                })
            }
            HostCall::Cancel { run, reason } => {
                if run == self.run.id {
                    let refusal = "a Run can't cancel itself; stop() ends it";
                    return Ok(refuse(refusal.to_owned()));
                }
                if started(self.writes_of(step)).any(|new| new.id == run) {
                    let run = Some(run);
                    return Ok(Box::pin(ready(Ok(Answer::Cancel { run, reason }))));
                }
                Box::pin(async move {
                    let id = run.clone();
                    let found = host.transact(move |tx| tx.run(&id)).await;
                    let Some(found) = found.map_err(CallFailure::Journal)? else {
                        let message = format!("there is no Run '{run}'");
                        return Err(CallFailure::Host(HostError::new(message)));
                    };
                    let run = (!found.state.is_finished()).then_some(run);
                    Ok(Answer::Cancel { run, reason })
                })
            }
        })
    }

    /// Finishes a host call, and returns what the workflow gets.
    async fn take_answer(
        &mut self,
        step: Option<String>,
        answer: Answer,
    ) -> Result<Result<Option<Value>, String>, Halt<H::JournalError>> {
        let step = step.as_deref();
        match answer {
            Answer::Value(value) => Ok(Ok(value)),
            Answer::Cancel { run, reason } => {
                if let Some(run) = run {
                    self.write(step, StepWrite::Cancel { run, reason }).await?;
                }
                Ok(Ok(None))
            }
            Answer::Start {
                existing,
                run,
                target,
            } => {
                let existing = existing.or_else(|| {
                    started(self.writes_of(step))
                        .find(|other| other.workflow == run.workflow && other.key == run.key)
                        .map(|other| other.id.clone())
                });
                if let Some(id) = existing {
                    return Ok(Ok(Some(json!(id))));
                }
                let start = StepWrite::Start {
                    run: run.clone(),
                    target,
                };
                if self.write(step, start).await? {
                    return Ok(Ok(Some(json!(run.id))));
                }
                // Another Run took the key in the meantime.
                let existing = run_with_key_of(&*self.host, &run).await;
                let existing = existing.map_err(|err| Halt::Broken(RunError::Journal(err)))?;
                Ok(Ok(existing.map(|id| json!(id))))
            }
        }
    }

    fn writes_of(&self, step: Option<&str>) -> &[StepWrite] {
        step.and_then(|step| self.writes.get(step))
            .map_or(&[], Vec::as_slice)
    }

    /// Keeps a change for the end of its Step. `onEnd` can make one outside a Step, and that one
    /// commits at once. Returns whether the change stands, as [`apply`] says.
    async fn write(
        &mut self,
        step: Option<&str>,
        write: StepWrite,
    ) -> Result<bool, Halt<H::JournalError>> {
        if let Some(step) = step {
            self.writes.entry(step.to_owned()).or_default().push(write);
            return Ok(true);
        }
        let now = self.host.now();
        let ready = self
            .commit(move |tx, run| apply(tx, &run.id, vec![write], now))
            .await?;
        self.wake(ready.as_deref().unwrap_or_default());
        Ok(ready.is_some())
    }

    /// Pauses the Run until its next retry, or holds it once those have run out. The calls that
    /// failed it run again when it resumes.
    async fn pause(&mut self, thrown: Thrown) -> Result<RunState, Halt<H::JournalError>> {
        let culprits = self.culprits(&thrown);
        let mut again = Vec::new();
        for name in &culprits {
            let mut record = self.records[name].clone();
            if let Some(settled) = &mut record.settled {
                match &mut settled.outcome {
                    CallOutcome::Failed { retry, .. } => *retry = true,
                    // Its function returned, and then something it had set off failed.
                    done @ CallOutcome::Done { .. } => {
                        *done = CallOutcome::Failed {
                            error: thrown.error.clone(),
                            calls: Vec::new(),
                            retry: true,
                        };
                    }
                }
                again.push(record);
            }
        }

        // A call that runs again didn't get the Run any further.
        let further = !self.finished.is_subset(&culprits);
        let used = if further { 0 } else { self.run.resumes };
        let waits = self.resume_after.take();
        let waits = waits.unwrap_or_else(|| self.host.resume_after());
        let wait = usize::try_from(used).ok().and_then(|used| waits.get(used));
        let due_at = wait.map(|wait| after(self.host.now(), *wait));
        let (state, wake) = self
            .commit(move |tx, run| {
                remove_run_call_timers(tx, &run.id, false)?;
                let mut wake = release_run_pools(tx, &run.id)?;
                merge_wake(
                    &mut wake,
                    release_run_concurrency(tx, &run.workflow, &run.id, false)?,
                );
                for record in &again {
                    tx.put_call(&run.id, record)?;
                    // They were read after the failure, which is before the retry ends.
                    tx.remove_clock_reads(&run.id, &record.name)?;
                }
                run.error = Some(thrown.error);
                if let Some(due_at) = due_at {
                    run.state = RunState::Paused;
                    run.resumes = used + 1;
                    let target = TimerTarget::Resume {
                        run: run.id.clone(),
                    };
                    tx.put_timer(&Timer { target, due_at })?;
                } else {
                    run.state = RunState::Held;
                    run.resumes = used;
                }
                tx.put_run(run)?;
                Ok((run.state, wake))
            })
            .await?;
        self.wake(&wake);
        Ok(state)
    }

    /// The calls to run again after an error: those it came from, and the failed calls whose errors
    /// those failed with. A call that returned is only one of them if it is the error's
    /// [`late_step`](Thrown::late_step).
    ///
    /// A failure that the workflow handled stays, because later calls may depend on it. There are
    /// three cases where that can't be told, and it runs again, too:
    ///
    /// - The error names no call, so any failure can be behind it.
    /// - A call it names has failed again after a retry. That call may depend on a failure that was
    ///   handled, and would then fail the same way for ever.
    /// - The failure came after that of a call to run again, which had others beside it. The
    ///   journal would hand it to the code before the retry ends, and the code may fail with it.
    ///
    /// Only calls that the code made in this drive count, and `onEnd` never has the body's run
    /// again. A failure that `step.try` handed back is a result, so it stays in every case.
    fn culprits(&self, thrown: &Thrown) -> BTreeSet<String> {
        let mut found = thrown.calls.clone();
        found.extend(thrown.late_step.clone());
        let unclear = found.is_empty() || found.iter().any(|name| self.retried.contains(name));
        let failures = || self.records.values().filter(|call| is_failure(call));
        found.extend(
            failures()
                .filter(|call| {
                    self.made.contains_key(&call.name) && (unclear || failed(call, true))
                })
                .map(|call| call.name.clone()),
        );

        let mut culprits = BTreeSet::new();
        while let Some(name) = found.pop() {
            let call = &self.records[&name];
            if !is_failure(call) && thrown.late_step.as_ref() != Some(&name) {
                // It has worked since the failure that names it.
                continue;
            }
            if !culprits.insert(name.clone()) {
                continue;
            }
            if let Some(CallOutcome::Failed { calls, .. }) =
                call.settled.as_ref().map(|end| &end.outcome)
            {
                found.extend(calls.iter().cloned());
            }
            if self.failed_beside_others.contains(&name) {
                let later = failures().filter(|other| order(other) > order(call));
                found.extend(later.map(|other| other.name.clone()));
            }
        }
        culprits
    }

    /// Writes to the journal, together with the clock values the code has read. They have to be
    /// there before anything outside the Run can depend on them.
    async fn commit<T: Send + 'static>(
        &self,
        work: impl for<'t> FnOnce(&mut H::Tx<'t>, &mut Run) -> Result<T, H::JournalError>
        + Send
        + 'static,
    ) -> Result<T, Halt<H::JournalError>> {
        let id = self.run.id.clone();
        let on_end = self.run.end.is_some();
        let expected_state = self.run.state;
        let reads = self.recorder.take_unsaved();
        self.host
            .transact(move |tx| {
                let Some(mut run) = tx.run(&id)? else {
                    return Ok(Err(Halt::Broken(RunError::UnknownRun(id))));
                };
                if run.state.is_finished() {
                    return Ok(Err(Halt::Moved(run.state)));
                }
                // It was cancelled in its body.
                if run.end.is_some() != on_end {
                    return Ok(Err(if run.state == RunState::Running {
                        Halt::Reload
                    } else {
                        Halt::Moved(run.state)
                    }));
                }
                if run.state != expected_state {
                    return Ok(Err(Halt::Moved(run.state)));
                }
                for read in &reads {
                    tx.put_clock_read(&id, read)?;
                }
                Ok(Ok(work(tx, &mut run)?))
            })
            .await
            .map_err(|err| Halt::Broken(RunError::Journal(err)))?
    }
}

/// The id of the Run that already has the key of a new one.
async fn run_with_key_of<H: WorkflowHost>(
    host: &H,
    new: &Run,
) -> Result<Option<RunId>, H::JournalError> {
    let (workflow, key) = (new.workflow.clone(), new.key.clone());
    let run = host.transact(move |tx| match key {
        Some(key) => tx.run_by_key(&workflow, &key),
        None => Ok(None),
    });
    Ok(run.await?.map(|run| run.id))
}

/// Keeps what a Run's code reads and writes between commits: clock values until the next one, and
/// `console` output until its Step ends.
struct Recorder<H> {
    host: Rc<H>,
    /// Whether the code is `onEnd`.
    on_end: bool,
    clock: RefCell<ClockState>,
    consoles: RefCell<BTreeMap<String, ConsoleCapture>>,
}

struct ClockState {
    journaled: BTreeMap<ClockKey, f64>,
    /// How many reads this drive made after each durable call.
    reads: BTreeMap<(ClockSource, Option<String>), u32>,
    unsaved: Vec<ClockRead>,
}

impl<H> Recorder<H> {
    fn new(host: Rc<H>, journaled: Vec<ClockRead>, on_end: bool) -> Self {
        Self {
            host,
            on_end,
            clock: RefCell::new(ClockState {
                journaled: journaled
                    .into_iter()
                    .map(|read| (read.key, read.value))
                    .collect(),
                reads: BTreeMap::new(),
                unsaved: Vec::new(),
            }),
            consoles: RefCell::default(),
        }
    }

    fn has_unsaved(&self) -> bool {
        !self.clock.borrow().unsaved.is_empty()
    }

    fn take_unsaved(&self) -> Vec<ClockRead> {
        std::mem::take(&mut self.clock.borrow_mut().unsaved)
    }

    /// Starts to capture an attempt's output, after what the journal has from earlier ones.
    fn open_console(&self, step: &str, earlier: &ConsoleLog) {
        let mut consoles = self.consoles.borrow_mut();
        consoles
            .entry(step.to_owned())
            .or_insert_with(|| ConsoleCapture::after(earlier.clone()));
    }

    /// What a Step's attempts have written.
    fn console(&self, step: &str) -> ConsoleLog {
        let consoles = self.consoles.borrow();
        consoles
            .get(step)
            .map_or_else(ConsoleLog::default, |capture| capture.log.clone())
    }
}

impl<H: WorkflowHost> RunObserver for Recorder<H> {
    fn read_journaled(&self, source: ClockSource, after: Option<String>) -> f64 {
        let mut clock = self.clock.borrow_mut();
        let reads = clock.reads.entry((source, after.clone())).or_default();
        let key = ClockKey {
            source,
            on_end: self.on_end,
            after,
            ordinal: *reads,
        };
        *reads += 1;
        if let Some(value) = clock.journaled.get(&key) {
            return *value;
        }
        let value = self.read_live(source);
        clock.unsaved.push(ClockRead { key, value });
        value
    }

    fn read_live(&self, source: ClockSource) -> f64 {
        match source {
            ClockSource::Now => self.host.now() as f64,
            ClockSource::Random => self.host.random(),
        }
    }

    fn log(&self, step: &str, level: ConsoleLevel, text: String) {
        let mut consoles = self.consoles.borrow_mut();
        let capture = consoles.entry(step.to_owned()).or_default();
        capture.push(level, text);
    }
}
