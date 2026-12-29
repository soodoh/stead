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
use serde::Serialize;
use serde_json::{Value, json};

use crate::console::{ConsoleCapture, ConsoleLevel, ConsoleLog};
use crate::controls::{
    NewestWorkflow, finish_run, format_deleted_key_error, format_payload_error, mark_running,
    new_run, newest_workflow, validate_payload,
};
use crate::duration::after;
use crate::host::{HostError, WorkflowHost};
use crate::journal::{
    CallKind, CallOutcome, CallRecord, ClockKey, ClockRead, ClockSource, JournalStore,
    MetadataChange, MetadataField, MetadataUpdate, Retrying, Settled, Timer, TimerTarget,
    VersionSource,
};
use crate::js::{
    CallSpec, EngineError, Event, HostCall, HostCallError, JsError, JsRun, Request, RunObserver,
    Thrown,
};
use crate::live::{Interrupt, LiveRuns};
use crate::load::PinnedModules;
use crate::queues::{
    merge_wake, release_pool_place, release_run_concurrency, release_run_pools,
    remove_run_call_timers, try_acquire_concurrency, try_acquire_pool,
};
use crate::run::{NewRun, Run, RunEnd, RunId, RunOutcome, RunState, RunSummary};
use crate::schema::Mismatch;
use crate::triggers::TriggerError;
use crate::version::VersionHash;
use crate::writes::{
    EntryVersion, StepWrite, apply, list_runs_with_writes, list_store_entries_with_writes, started,
    written_entry, written_entry_count,
};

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
    /// A Run of this Workflow with this key was deleted, so the key can't be started again.
    DeletedKey {
        /// The Workflow's name.
        workflow: String,
        /// The key that belonged to a deleted Run.
        key: String,
    },
    /// The payload did not fit the Workflow's `payload` schema.
    InvalidPayload {
        /// The Workflow's name.
        workflow: String,
        /// Every mismatch reported by the schema validator.
        mismatches: Vec<Mismatch>,
    },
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
            Self::DeletedKey { workflow, key } => {
                f.write_str(&format_deleted_key_error(workflow, key))
            }
            Self::InvalidPayload {
                workflow,
                mismatches,
            } => f.write_str(&format_payload_error(workflow, mismatches)),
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
    /// calls and while waiting on timers, Pools or `concurrency`. Dropping the future drops the
    /// context. Driving the Run again then replays it from the top: a durable call that has a
    /// result returns it, and one that was cut off runs again. The same happens to a Run that is
    /// paused or held, or that moves to another version.
    ///
    /// Once the body has ended, it never runs again. `onEnd` runs in a context of its own, so it
    /// never sees what the body left in the module's variables, whether or not Steady restarted.
    ///
    /// If another transaction changes the Run's state away from what this drive expects (such as
    /// cancelling or finishing a [`RunState::Running`] or [`RunState::Waiting`] Run), this records
    /// nothing more and returns the new state at the Run's next write.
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
                Begun::Ready { loaded, wake } => {
                    for waiter in &wake {
                        self.live.interrupt(waiter);
                        self.host.wake(waiter);
                    }
                    *loaded
                }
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
    /// Whether `Loaded::begin` just switched `run.version` from `upgrade_to`.
    upgraded: bool,
    /// Pools held by this Run when the drive began; any that replay does not re-enter (for example
    /// after an upgrade dropped a `within` block, including across a crash/restart) are released
    /// before new live work starts.
    unentered_held_pools: BTreeSet<String>,
}

enum Begun {
    Ready {
        loaded: Box<Loaded>,
        /// Waiting Runs unblocked when an upgrade released queued Pool places.
        wake: Vec<RunId>,
    },
    /// Someone changed its state since it was last loaded.
    Moved(RunState),
}

impl Loaded {
    /// The `first` load of a drive has any unfinished Run go on, whatever stopped it. Later ones
    /// leave a Run alone that isn't [`RunState::Running`] or [`RunState::Waiting`] any more.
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
        let mut upgraded = false;
        if let Some(newer) = run.upgrade_to.take() {
            run.version = newer;
            changed = true;
            upgraded = true;
        }
        let Some(source) = tx.version(&run.version)? else {
            return Ok(Err(RunError::UnknownVersion(run.version)));
        };
        let mut wake = Vec::new();
        if upgraded {
            // Clear pending call timers and unheld Pool queue entries so anything dropped by the
            // new version cannot leak or head-of-line block other Runs. Kept sleeps re-arm from
            // their preserved `CallRecord::due_at`; held Pools not re-entered are released after
            // replay catches up.
            remove_run_call_timers(tx, &run.id, false)?;
            wake = release_run_pools(tx, &run.id, true)?;
        }
        let unentered_held_pools: BTreeSet<String> = tx
            .run_pool_places(&run.id)?
            .into_iter()
            .filter(|place| place.held)
            .map(|place| place.pool)
            .collect();
        if run.state != RunState::Waiting {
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
        Ok(Ok(Begun::Ready {
            loaded: Box::new(Self {
                calls,
                names_of_body: others.into_iter().map(|call| call.name).collect(),
                next_order,
                clock: tx.clock_reads(&id)?,
                metadata: tx.metadata_updates(&id)?,
                upgraded,
                unentered_held_pools,
                run,
                source,
            }),
            wake,
        }))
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
    /// A Run with `(workflow, key)` was deleted, leaving a receipt.
    DeletedKey { workflow: String, key: String },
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
    /// The Run may have been cancelled, moved, or unblocked from a Pool or `concurrency` wait.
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
    /// An already-settled `within` Pool replaying its body without re-acquiring a place.
    PoolReplayStart(String),
    /// An unsettled `within` Pool that already acquired a place before restart, re-entering at its
    /// original `entered_order`.
    PoolLiveStart(String),
    /// A waiting `within` Pool whose place was just acquired in [`Drive::poll_waiting_pools`].
    PoolAcquiredStart(String, u64),
    PoolEnd(String),
}

/// A durable call the code made, with the enclosing `within` Pools active at the call site.
struct Made {
    spec: CallSpec,
    pools: Vec<String>,
    /// Highest journal order of any event delivered while this call waited in `self.called`, used
    /// to avoid preserving a stale `entered_order` when a Pool runs after a higher-order event
    /// bypassed it while it was pending.
    seen_order: Option<u64>,
}

/// Outcome of one transaction trying to acquire a Workflow's `concurrency` slot.
enum ConcurrencyStep {
    Acquired {
        next_state: RunState,
        wake: Vec<RunId>,
    },
    Waiting {
        wake: Vec<RunId>,
    },
    Upgrade,
}

/// Outcome of one transaction trying to acquire a `within` Pool place.
enum PoolStart {
    Upgrade,
    Acquired {
        record: CallRecord,
        next_order: u64,
        wake: Vec<RunId>,
    },
    Waiting {
        record: Option<CallRecord>,
    },
}

/// Result of [`Drive::acquire_pool_place`].
enum PoolAcquire {
    Upgrade,
    Acquired,
    Waiting,
}

/// Outcome of one transaction polling queued `within` Pools.
enum PollPools {
    Upgrade,
    Polled {
        acquired: Vec<(String, CallRecord)>,
        next_order: u64,
        wake: Vec<RunId>,
    },
}

/// How a `within` Pool reached [`PoolState::Ending`], deciding whether settling it counts as
/// forward progress and whether it holds a Pool place to release.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PoolEndMode {
    /// Live Pool acquisition that was not already settled (`made_progress` on success, releases
    /// its Pool place).
    Live,
    /// Already-settled Pool that reacquired a place (`!made_progress`, releases its Pool place).
    Reacquired,
    /// Already-settled Pool that replayed without acquiring a place (`!made_progress`, no Pool
    /// place to release).
    Replaying,
}

/// Lifecycle of one active `within(pool, …)` call in the current drive.
enum PoolState {
    /// Queued in the Pool waiting for a place. When `reacquiring` is true, this was promoted from
    /// `Replaying` (`fn` is already running).
    Waiting { limit: u32, reacquiring: bool },
    /// `fn` ended while replaying, queued for, or holding a reacquired Pool place; awaiting
    /// outcome and causal order check, releasing the place when `has_place` is true, and returning
    /// to `Replaying { ended: true }` if unchanged or transitioning to `Ending` otherwise.
    FinishingReplay {
        error: Option<Thrown>,
        has_place: bool,
    },
    /// Acquired a Pool place while polling waiting Pools; awaiting `Event::StartPool` delivery in
    /// `entered_order`.
    Starting { entered_order: u64 },
    /// Holds a Pool place while `fn` runs (`reacquiring` is true when promoted from `Replaying`
    /// or re-entered from `unentered_held_pools` on restart).
    Held { reacquiring: bool },
    /// `fn` ended while holding, replaying, or finishing reacquisition of a Pool place; awaiting
    /// commit to settle (and release the place when `mode` holds one).
    Ending {
        error: Option<Thrown>,
        mode: PoolEndMode,
    },
    /// Already settled in an earlier drive; `fn` is replaying without holding a Pool place.
    Replaying { ended: bool },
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
    /// Fields that have already taken a live update in this drive (inside or outside a Step), so
    /// subsequent updates to those fields are never suppressed by earlier journal entries.
    updated_live: BTreeSet<MetadataField>,
}

impl MetadataState {
    fn from_journal(updates: Vec<MetadataUpdate>, retried: &BTreeSet<String>) -> Self {
        let next_seq = updates
            .iter()
            .map(|update| update.sequence)
            .max()
            .map_or(0, |seq| seq + 1);
        let mut recorded = BTreeMap::new();
        for update in updates {
            if update.step.is_none()
                && !update
                    .after
                    .as_deref()
                    .is_some_and(|after| retried.contains(after))
            {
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
            updated_live: BTreeSet::new(),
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
        if !self.updated_live.contains(&field) && self.recorded.get(&key) == Some(change) {
            return None;
        }
        Some(key)
    }
}

/// Ensures `run` is persisted in [`RunState::Running`] with `started_at` set.
fn ensure_running<S: JournalStore>(tx: &mut S, run: &mut Run, now: i64) -> Result<(), S::Error> {
    ensure_running_progress(tx, run, now, false)
}

/// Ensures `run` is persisted in [`RunState::Running`] with `started_at` set, resetting
/// `run.resumes` to `0` when `made_progress` is true.
fn ensure_running_progress<S: JournalStore>(
    tx: &mut S,
    run: &mut Run,
    now: i64,
    made_progress: bool,
) -> Result<(), S::Error> {
    let reset_resumes = made_progress && run.resumes != 0;
    if reset_resumes || run.state != RunState::Running || run.started_at.is_none() {
        if reset_resumes {
            run.resumes = 0;
        }
        run.state = RunState::Running;
        run.started_at.get_or_insert(now);
        tx.put_run(run)?;
    }
    Ok(())
}

/// Persists a `within` Pool's entry in the journal, stamping `entered_order` if none was
/// preserved. When `reacquiring` is true, `record.settled` stays intact so replay can still close
/// the Pool at its original `settled.order` if its outcome and causal order are unchanged.
fn record_pool_entry<S: JournalStore>(
    tx: &mut S,
    run_id: &RunId,
    record: &mut CallRecord,
    next_order: &mut u64,
    reacquiring: bool,
) -> Result<(), S::Error> {
    let mut changed = !reacquiring;
    if !reacquiring {
        record.settled = None;
    }
    if record.entered_order.is_none() {
        record.entered_order = Some(*next_order);
        *next_order += 1;
        changed = true;
    }
    if changed {
        tx.put_call(run_id, record)?;
    }
    Ok(())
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
    /// Highest journal order of any call entry or settlement delivered in this drive.
    last_delivered_order: Option<u64>,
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
    /// Active `within(pool, …)` calls and their lifecycle states.
    pools: BTreeMap<String, PoolState>,
    /// Whether `Loaded::begin` switched `run.version` from `upgrade_to`.
    upgraded: bool,
    /// Held Pool places from before this drive that have not yet been re-entered during replay.
    unentered_held_pools: BTreeSet<String>,
    /// Journaled metadata state for `title()`, `tags()`, and `subject()`.
    metadata: MetadataState,
    /// Open host calls, Step retry backoff timers, and durable `sleep` timers.
    waits: FuturesUnordered<WaitFuture<H::JournalError>>,
    /// How many host calls haven't ended.
    open_host_calls: usize,
    /// How many top-level (`onEnd`) host calls outside Steps haven't ended.
    open_top_level_host_calls: usize,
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
        let retried: BTreeSet<String> = calls
            .iter()
            .filter(|call| failed(call, true))
            .map(|call| call.name.clone())
            .collect();
        let metadata = MetadataState::from_journal(loaded.metadata, &retried);
        Self {
            recorder: Rc::new(Recorder::new(Rc::clone(&host), loaded.clock, on_end)),
            host,
            live,
            interrupt,
            run: loaded.run,
            names_of_body: loaded.names_of_body,
            resume_after: None,
            retried,
            records: calls
                .into_iter()
                .map(|call| (call.name.clone(), call))
                .collect(),
            next_order: loaded.next_order,
            last_delivered_order: None,
            made: BTreeMap::new(),
            called: VecDeque::new(),
            running: BTreeSet::new(),
            ending: Vec::new(),
            backing_off: BTreeSet::new(),
            sleeping: BTreeSet::new(),
            pools: BTreeMap::new(),
            upgraded: loaded.upgraded,
            unentered_held_pools: loaded.unentered_held_pools,
            metadata,
            waits: FuturesUnordered::new(),
            open_host_calls: 0,
            open_top_level_host_calls: 0,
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
            let wake = self
                .commit(|tx, run| {
                    let wake = release_run_pools(tx, &run.id, false)?;
                    run.stop_agents = false;
                    tx.put_run(run)?;
                    Ok(wake)
                })
                .await?;
            self.unentered_held_pools.clear();
            self.wake(&wake);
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
        let upgraded = self.upgraded;
        loop {
            let now = self.host.now();
            let step = self
                .commit(move |tx, run| {
                    if run.upgrade_to.is_some() {
                        return Ok(ConcurrencyStep::Upgrade);
                    }
                    let outcome = try_acquire_concurrency(tx, &run.workflow, &run.id, limit)?;
                    if outcome.acquired {
                        if !outcome.was_held || upgraded || run.started_at.is_none() {
                            ensure_running(tx, run, now)?;
                        }
                        Ok(ConcurrencyStep::Acquired {
                            next_state: run.state,
                            wake: outcome.wake,
                        })
                    } else {
                        // Release any held Pool places while queued for concurrency so an upgraded
                        // Run cannot AB-BA deadlock against a Run holding concurrency and waiting
                        // on the same Pool.
                        let wake = release_run_pools(tx, &run.id, false)?;
                        let on_end = run.end.is_some();
                        for mut call in tx.calls(&run.id)? {
                            if call.on_end == on_end
                                && call.kind == CallKind::Pool
                                && call.settled.is_none()
                                && call.entered_order.is_some()
                            {
                                call.entered_order = None;
                                tx.put_call(&run.id, &call)?;
                            }
                        }
                        if run.state != RunState::Waiting {
                            run.state = RunState::Waiting;
                            tx.put_run(run)?;
                        }
                        Ok(ConcurrencyStep::Waiting { wake })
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
                ConcurrencyStep::Waiting { wake } => {
                    self.run.state = RunState::Waiting;
                    self.unentered_held_pools.clear();
                    for record in self.records.values_mut() {
                        if record.kind == CallKind::Pool && record.settled.is_none() {
                            record.entered_order = None;
                        }
                    }
                    self.wake(&wake);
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
                ensure_running(tx, run, now)?;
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
                let mut wake = release_run_pools(tx, &run.id, false)?;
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
                        if !closed || step.as_deref().is_some_and(|s| self.running.contains(s)) {
                            inbox.extend(self.set_metadata(js, id, step, after, change).await?);
                        }
                    }
                    Request::StepEnded { name, result } => self.ending.push((name, result)),
                    Request::PoolEnded { name, error } => match self.pools.get(&name) {
                        Some(PoolState::Replaying { ended: false }) => {
                            self.pools.insert(
                                name,
                                PoolState::FinishingReplay {
                                    error,
                                    has_place: false,
                                },
                            );
                        }
                        Some(PoolState::Held { reacquiring: false }) => {
                            self.pools.insert(
                                name,
                                PoolState::Ending {
                                    error,
                                    mode: PoolEndMode::Live,
                                },
                            );
                        }
                        Some(
                            PoolState::Held { reacquiring: true }
                            | PoolState::Waiting {
                                reacquiring: true, ..
                            },
                        ) => {
                            self.pools.insert(
                                name,
                                PoolState::FinishingReplay {
                                    error,
                                    has_place: true,
                                },
                            );
                        }
                        _ => {}
                    },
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
                if let Some((name, error, has_place)) = self.take_finishing_replay_pool() {
                    self.finish_replaying_pool(name, error, has_place).await?;
                    continue;
                }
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
                            if let Some(o) = self.records.get(&name).and_then(order) {
                                self.note_seen_order(o);
                            }
                            inbox.extend(self.settle(js, name, outcome).await?);
                        }
                        Recorded::PoolReplayStart(name) => {
                            if let Some(o) = self
                                .records
                                .get(&name)
                                .and_then(|c| c.entered_order.or_else(|| order(c)))
                            {
                                self.note_seen_order(o);
                            }
                            let state = if self.unentered_held_pools.remove(&name) {
                                PoolState::Held { reacquiring: true }
                            } else {
                                PoolState::Replaying { ended: false }
                            };
                            self.pools.insert(name.clone(), state);
                            inbox.extend(js.deliver(Event::StartPool { name }).await?);
                        }
                        Recorded::PoolLiveStart(name) => {
                            inbox.extend(self.start_call(js, name).await?);
                        }
                        Recorded::PoolAcquiredStart(name, entered) => {
                            self.note_seen_order(entered);
                            self.pools
                                .insert(name.clone(), PoolState::Held { reacquiring: false });
                            inbox.extend(js.deliver(Event::StartPool { name }).await?);
                        }
                        Recorded::PoolEnd(name) => {
                            if let Some(o) = self.records.get(&name).and_then(order) {
                                self.note_seen_order(o);
                            }
                            self.pools.remove(&name);
                            if self.has_other_open_calls()
                                && self.records.get(&name).is_some_and(is_failure)
                            {
                                self.failed_beside_others.insert(name.clone());
                            }
                            inbox.extend(js.deliver(Event::FinishPool { name }).await?);
                        }
                    }
                    continue;
                }
            }

            if (closed || self.top_level_host_call_pool_order_barrier().is_none())
                && let Some((name, result)) = self.next_ended_step(js).await?
            {
                inbox.extend(self.end_attempt(js, name, result, closed).await?);
                continue;
            }
            if !closed
                && self.top_level_host_call_pool_order_barrier().is_none()
                && let Some((name, error, mode)) = self.take_ending_pool()
            {
                inbox.extend(self.end_pool(js, name, error, mode).await?);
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
                if !self.unentered_held_pools.is_empty() && self.open_top_level_host_calls == 0 {
                    self.release_dropped_held_pools().await?;
                }
                if let Some(name) = self.next_runnable_call() {
                    inbox.extend(self.start_call(js, name).await?);
                    continue;
                }
                let at_rest =
                    self.running.is_empty() && self.waits.is_empty() && self.pools.is_empty();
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
                    } else {
                        self.open_top_level_host_calls -= 1;
                    }
                    let result = match result {
                        Ok(answer) => self.take_answer(step, answer).await?,
                        Err(CallFailure::Host(err)) => Err(HostCallError::Message(err.message)),
                        Err(CallFailure::DeletedKey { workflow, key }) => {
                            Err(HostCallError::DeletedKey { workflow, key })
                        }
                        Err(CallFailure::Journal(err)) => {
                            return Err(Halt::Broken(RunError::Journal(err)));
                        }
                    };
                    inbox.extend(js.deliver(Event::SettleHostCall { id, result }).await?);
                }
                Wake::Waited(Waited::Backoff { step }) => {
                    if !closed && !self.upgrading {
                        self.backing_off.remove(&step);
                        if self.top_level_host_call_pool_order_barrier().is_some() {
                            self.called.push_back(step);
                        } else {
                            inbox.extend(self.start_attempt(js, step).await?);
                        }
                    }
                }
                Wake::Waited(Waited::Sleep { name }) => {
                    self.sleeping.remove(&name);
                    if !closed && !self.upgrading {
                        if self.top_level_host_call_pool_order_barrier().is_some() {
                            self.called.push_back(name);
                        } else {
                            inbox.extend(self.finish_sleep(js, name).await?);
                        }
                    }
                }
                // The Run's state is checked with every commit, and waiting Pools may now be free.
                Wake::Interrupted => {
                    if !closed && !self.upgrading && self.has_waiting_pools() {
                        self.poll_waiting_pools().await?;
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
        let waiting_on_pools = self.has_waiting_pools();
        poll_fn(|cx| {
            if self.interrupt.poll(cx).is_ready() {
                return Poll::Ready(Wake::Interrupted);
            }
            match self.waits.poll_next_unpin(cx) {
                Poll::Ready(Some(waited)) => Poll::Ready(Wake::Waited(waited)),
                Poll::Ready(None) if waiting_on_pools => Poll::Pending,
                Poll::Ready(None) => Poll::Ready(Wake::Nothing),
                Poll::Pending => Poll::Pending,
            }
        })
        .await
    }

    fn has_waiting_pools(&self) -> bool {
        self.pools
            .values()
            .any(|state| matches!(state, PoolState::Waiting { .. }))
    }

    fn has_active_work(&self) -> bool {
        self.has_active_work_excluding(None)
    }

    fn has_active_work_excluding(&self, pending_pool: Option<&str>) -> bool {
        !self.running.is_empty()
            || !self.backing_off.is_empty()
            || self.open_host_calls != 0
            || !self.ending.is_empty()
            || self.pools.values().any(|state| {
                matches!(
                    state,
                    PoolState::FinishingReplay { .. }
                        | PoolState::Starting { .. }
                        | PoolState::Ending { .. }
                        | PoolState::Replaying { ended: true }
                )
            })
            || self.called.iter().any(|name| {
                !self.is_blocked_by_waiting_pool(name)
                    && pending_pool.is_none_or(|pool| {
                        !self
                            .made
                            .get(name)
                            .is_some_and(|made| made.pools.iter().any(|p| p == pool))
                    })
            })
    }

    fn only_waiting(&self) -> bool {
        !self.has_active_work() && (!self.sleeping.is_empty() || self.has_waiting_pools())
    }

    fn has_other_open_calls(&self) -> bool {
        !self.called.is_empty()
            || !self.running.is_empty()
            || !self.backing_off.is_empty()
            || !self.sleeping.is_empty()
            || !self.pools.is_empty()
    }

    fn is_blocked_by_waiting_pool(&self, name: &str) -> bool {
        self.made.get(name).is_some_and(|made| {
            made.pools
                .iter()
                .any(|pool| matches!(self.pools.get(pool), Some(PoolState::Waiting { .. })))
        })
    }

    fn enclosing_replaying_pool(&self, name: &str) -> Option<String> {
        self.made
            .get(name)?
            .pools
            .iter()
            .find(|pool| {
                matches!(
                    self.pools.get(*pool),
                    Some(PoolState::Replaying { ended: false })
                )
            })
            .cloned()
    }

    fn blocked_by_top_level_host_call(&self, name: &str) -> bool {
        self.open_top_level_host_calls > 0
            && self.made.get(name).is_some_and(|made| {
                made.pools.iter().any(|pool| {
                    matches!(
                        self.pools.get(pool),
                        Some(
                            PoolState::Replaying { ended: false }
                                | PoolState::Held { reacquiring: true }
                        )
                    )
                })
            })
    }

    /// Returns an enclosing `PoolState::Replaying { ended: false }` Pool that must be reacquired
    /// before starting `name`.
    ///
    /// Skips enclosing Pools when re-entering an already-held `within` Pool on restart
    /// (`unentered_held_pools`). Retried `within` Pools are deferred in [`Self::next_recorded`]
    /// via [`Self::should_defer_retry`] so settled enclosing Pools close first when unchanged and
    /// are reacquired via [`Self::next_runnable_call`] if an upgrade keeps them open.
    fn enclosing_replaying_pool_to_reacquire(&self, name: &str) -> Option<String> {
        let made = self.made.get(name)?;
        if matches!(made.spec, CallSpec::Pool { .. }) && self.unentered_held_pools.contains(name) {
            return None;
        }
        self.enclosing_replaying_pool(name)
    }

    /// Order barrier active only while a top-level (`onEnd`) host call is in flight
    /// (`self.open_top_level_host_calls > 0`) alongside an open settled Pool in
    /// `Replaying { ended: false }`, `Held { reacquiring: true }`, or
    /// `Waiting { reacquiring: true, .. }`.
    ///
    /// Returns the lowest journaled `settled.order` among those open settled Pools, or `None` when
    /// no top-level host call is in flight or no settled Pool is still open. Recorded events at or
    /// after this order and all live launches/settlements wait until the barrier clears so nothing
    /// can advance `last_delivered_order` past an unchanged Pool's `settled.order`.
    fn top_level_host_call_pool_order_barrier(&self) -> Option<u64> {
        if self.open_top_level_host_calls == 0 {
            return None;
        }
        self.pools
            .iter()
            .filter_map(|(name, state)| {
                matches!(
                    state,
                    PoolState::Replaying { ended: false }
                        | PoolState::Held { reacquiring: true }
                        | PoolState::Waiting {
                            reacquiring: true,
                            ..
                        }
                )
                .then(|| self.records.get(name).and_then(order))
                .flatten()
            })
            .min()
    }

    fn pool_live_start_order(&self, name: &str, call: &CallRecord) -> u64 {
        self.preserved_entered_order(name, call)
            .unwrap_or(self.next_order)
    }

    /// Whether starting retried call `name` in [`Self::next_retry`] or [`Self::next_recorded`]
    /// should wait for an enclosing replaying or ending Pool to finish closing via replay,
    /// [`Self::end_pool`], or an in-flight top-level (`onEnd`) host call.
    fn should_defer_retry(&self, name: &str) -> bool {
        if self.blocked_by_top_level_host_call(name) {
            return true;
        }
        let Some(made) = self.made.get(name) else {
            return false;
        };
        let call_order = self.records.get(name).and_then(order);
        made.pools.iter().any(|pool| match self.pools.get(pool) {
            Some(
                PoolState::Replaying { ended: true }
                | PoolState::FinishingReplay { .. }
                | PoolState::Ending { .. },
            ) => true,
            Some(PoolState::Replaying { ended: false } | PoolState::Held { reacquiring: true }) => {
                call_order.is_some_and(|call_order| {
                    self.records
                        .get(pool)
                        .and_then(order)
                        .is_some_and(|pool_order| pool_order < call_order)
                })
            }
            _ => false,
        })
    }

    fn note_seen_order(&mut self, order: u64) {
        self.last_delivered_order = Some(
            self.last_delivered_order
                .map_or(order, |max| max.max(order)),
        );
        for name in &self.called {
            if let Some(made) = self.made.get_mut(name) {
                made.seen_order = Some(made.seen_order.map_or(order, |max| max.max(order)));
            }
        }
    }

    fn preserved_entered_order(&self, name: &str, call: &CallRecord) -> Option<u64> {
        let entered = call.entered_order?;
        let seen = self.made.get(name).and_then(|made| made.seen_order);
        seen.is_none_or(|max| entered > max).then_some(entered)
    }

    fn take_finishing_replay_pool(&mut self) -> Option<(String, Option<Thrown>, bool)> {
        let name = self.pools.iter().find_map(|(name, state)| {
            matches!(state, PoolState::FinishingReplay { .. }).then(|| name.clone())
        })?;
        let Some(PoolState::FinishingReplay { error, has_place }) = self.pools.remove(&name) else {
            unreachable!();
        };
        Some((name, error, has_place))
    }

    fn take_ending_pool(&mut self) -> Option<(String, Option<Thrown>, PoolEndMode)> {
        let name = self.pools.iter().find_map(|(name, state)| {
            matches!(state, PoolState::Ending { .. }).then(|| name.clone())
        })?;
        let Some(PoolState::Ending { error, mode }) = self.pools.remove(&name) else {
            unreachable!();
        };
        Some((name, error, mode))
    }

    /// Releases any held Pool places from before this drive that replay did not re-enter (for
    /// example after an upgrade dropped a `within` block, including across a crash/restart).
    async fn release_dropped_held_pools(&mut self) -> Result<(), Halt<H::JournalError>> {
        let dropped: Vec<String> = std::mem::take(&mut self.unentered_held_pools)
            .into_iter()
            .collect();
        if dropped.is_empty() {
            return Ok(());
        }
        let mut cleared_records = Vec::new();
        for pool in &dropped {
            if let Some(record) = self.records.get_mut(pool)
                && record.settled.is_none()
                && record.entered_order.is_some()
            {
                record.entered_order = None;
                cleared_records.push(record.clone());
            }
        }
        let wake = self
            .commit(move |tx, run| {
                let mut wake = Vec::new();
                for pool in dropped {
                    merge_wake(&mut wake, release_pool_place(tx, &pool, &run.id, &pool)?);
                }
                for record in &cleared_records {
                    tx.put_call(&run.id, record)?;
                }
                Ok(wake)
            })
            .await?;
        self.wake(&wake);
        Ok(())
    }

    fn note_call(&mut self, name: String, spec: CallSpec, pools: Vec<String>) {
        // What a recorded failure means is up to the source that runs now.
        if let Some(record) = self.records.get_mut(&name) {
            record.kind = spec.kind();
        }
        self.made.insert(
            name.clone(),
            Made {
                spec,
                pools,
                seen_order: None,
            },
        );
        self.called.push_back(name);
    }

    /// Starts a durable call according to its kind, first re-acquiring any enclosing `within` Pool
    /// that is still replaying its body (for example after `resume_latest` added a new call or a
    /// `late_step` inside `within` is retrying). Already-ended replaying Pools are left to finish
    /// cleanly via `Recorded::PoolEnd`, and held `within` Pools re-entered on restart skip
    /// enclosing replaying Pools.
    async fn start_call(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        if let Some(pool) = self.enclosing_replaying_pool_to_reacquire(&name) {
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

    /// Commits acquiring or queuing a single Pool place and updates `self.pools` / `self.records`.
    async fn acquire_pool_place(
        &mut self,
        mut record: CallRecord,
        limit: u32,
        reacquiring: bool,
    ) -> Result<PoolAcquire, Halt<H::JournalError>> {
        let name = record.name.clone();
        let now = self.host.now();
        let mut next_order = self.next_order;
        let enter_waiting = !self.has_active_work_excluding(Some(&name));
        let step = self
            .commit(move |tx, run| {
                if run.upgrade_to.is_some() {
                    return Ok(PoolStart::Upgrade);
                }
                let outcome = try_acquire_pool(tx, &record.name, &run.id, &record.name, limit)?;
                if outcome.acquired {
                    record_pool_entry(tx, &run.id, &mut record, &mut next_order, reacquiring)?;
                    ensure_running(tx, run, now)?;
                    Ok(PoolStart::Acquired {
                        record,
                        next_order,
                        wake: outcome.wake,
                    })
                } else {
                    let record = if !reacquiring {
                        record.settled = None;
                        record.entered_order = None;
                        tx.put_call(&run.id, &record)?;
                        Some(record)
                    } else {
                        None
                    };
                    if enter_waiting && run.state != RunState::Waiting {
                        run.state = RunState::Waiting;
                        tx.put_run(run)?;
                    }
                    Ok(PoolStart::Waiting { record })
                }
            })
            .await?;
        match step {
            PoolStart::Upgrade => {
                self.upgrading = true;
                Ok(PoolAcquire::Upgrade)
            }
            PoolStart::Acquired {
                record,
                next_order,
                wake,
            } => {
                self.unentered_held_pools.remove(&name);
                self.next_order = next_order;
                if !reacquiring && let Some(entered) = record.entered_order {
                    self.note_seen_order(entered);
                }
                self.records.insert(name.clone(), record);
                self.pools.insert(name, PoolState::Held { reacquiring });
                self.run.state = RunState::Running;
                self.wake(&wake);
                Ok(PoolAcquire::Acquired)
            }
            PoolStart::Waiting { record } => {
                if let Some(record) = record {
                    self.records.insert(name.clone(), record);
                }
                self.pools
                    .insert(name, PoolState::Waiting { limit, reacquiring });
                if enter_waiting {
                    self.run.state = RunState::Waiting;
                }
                Ok(PoolAcquire::Waiting)
            }
        }
    }

    /// Promotes an already-settled `within` Pool that was replaying into a live Pool acquisition
    /// because an inner call needs to execute live while holding it.
    ///
    /// `record.settled` stays intact while queued and held so a crash before `fn` ends still
    /// replays via `PoolReplayStart` in order and finishing with an unchanged outcome and causal
    /// order can close the Pool at its original `settled.order`.
    async fn reacquire_replaying_pool(
        &mut self,
        pool: String,
    ) -> Result<(), Halt<H::JournalError>> {
        let CallSpec::Pool { limit } = self.made[&pool].spec else {
            return Ok(());
        };
        let record = self.records[&pool].clone();
        self.acquire_pool_place(record, limit, true).await?;
        Ok(())
    }

    /// Finishes a replaying or reacquiring Pool (queued or held) whose `fn` ended. When no event at
    /// or beyond its journaled `settled.order` has been delivered in this drive and its outcome
    /// matches the journaled settlement, this releases the Pool place (when `has_place` is true)
    /// without modifying `settled` and returns the Pool to `PoolState::Replaying { ended: true }`
    /// so `Recorded::PoolEnd` closes it at its original `settled.order`; otherwise it transitions
    /// to `PoolState::Ending` so [`Self::take_ending_pool`] settles it at `next_order` (releasing
    /// the place only when `has_place` is true) after [`Self::next_recorded`] replays
    /// earlier-ordered settled siblings.
    async fn finish_replaying_pool(
        &mut self,
        name: String,
        error: Option<Thrown>,
        has_place: bool,
    ) -> Result<(), Halt<H::JournalError>> {
        let matches_recorded = self
            .records
            .get(&name)
            .and_then(|call| call.settled.as_ref())
            .is_some_and(|settled| {
                self.last_delivered_order
                    .is_none_or(|max| max < settled.order)
                    && match (&error, &settled.outcome) {
                        (None, CallOutcome::Done { .. }) => true,
                        (
                            Some(thrown),
                            CallOutcome::Failed {
                                error,
                                calls,
                                retry: false,
                            },
                        ) => &thrown.error == error && &thrown.calls == calls,
                        _ => false,
                    }
            });
        if !matches_recorded {
            let mode = if has_place {
                PoolEndMode::Reacquired
            } else {
                PoolEndMode::Replaying
            };
            self.pools.insert(name, PoolState::Ending { error, mode });
            return Ok(());
        }
        if has_place {
            let now = self.host.now();
            let pool = name.clone();
            let wake = self
                .commit(move |tx, run| {
                    let wake = release_pool_place(tx, &pool, &run.id, &pool)?;
                    ensure_running(tx, run, now)?;
                    Ok(wake)
                })
                .await?;
            self.run.state = RunState::Running;
            self.wake(&wake);
        }
        self.pools
            .insert(name, PoolState::Replaying { ended: true });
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
            .filter(|call| call.settled.is_none() || failed(call, true));
        let preserved_entered = earlier.and_then(|call| self.preserved_entered_order(&name, call));
        let record = CallRecord {
            name: name.clone(),
            kind: CallKind::Pool,
            on_end: self.run.end.is_some(),
            started_at: earlier
                .filter(|call| call.settled.is_none())
                .map_or(now, |call| call.started_at),
            due_at: None,
            entered_order: preserved_entered,
            retrying: None,
            settled: None,
            console: ConsoleLog::default(),
        };
        match self.acquire_pool_place(record, limit, false).await? {
            PoolAcquire::Upgrade => {
                self.called.push_front(name);
                Ok(Vec::new())
            }
            PoolAcquire::Acquired => Ok(js.deliver(Event::StartPool { name }).await?),
            PoolAcquire::Waiting => Ok(Vec::new()),
        }
    }

    /// Retries acquiring every Pool this Run is currently queued in.
    async fn poll_waiting_pools(&mut self) -> Result<(), Halt<H::JournalError>> {
        let waiting: Vec<(String, u32, bool, CallRecord)> = self
            .pools
            .iter()
            .filter_map(|(name, state)| match state {
                PoolState::Waiting { limit, reacquiring } => Some((
                    name.clone(),
                    *limit,
                    *reacquiring,
                    self.records[name].clone(),
                )),
                _ => None,
            })
            .collect();
        let now = self.host.now();
        let mut next_order = self.next_order;
        let outcome = self
            .commit(move |tx, run| {
                if run.upgrade_to.is_some() {
                    return Ok(PollPools::Upgrade);
                }
                let mut acquired = Vec::new();
                let mut wake = Vec::new();
                for (pool, limit, reacquiring, mut record) in waiting {
                    let acquired_place = try_acquire_pool(tx, &pool, &run.id, &pool, limit)?;
                    if acquired_place.acquired {
                        record_pool_entry(tx, &run.id, &mut record, &mut next_order, reacquiring)?;
                        acquired.push((pool, record));
                        merge_wake(&mut wake, acquired_place.wake);
                    }
                }
                if !acquired.is_empty() {
                    ensure_running(tx, run, now)?;
                }
                Ok(PollPools::Polled {
                    acquired,
                    next_order,
                    wake,
                })
            })
            .await?;
        let PollPools::Polled {
            acquired,
            next_order: new_next_order,
            wake,
        } = outcome
        else {
            self.upgrading = true;
            return Ok(());
        };
        self.next_order = new_next_order;
        self.wake(&wake);
        for (pool, record) in acquired {
            let Some(PoolState::Waiting { reacquiring, .. }) = self.pools.remove(&pool) else {
                continue;
            };
            self.unentered_held_pools.remove(&pool);
            let entered_order = record
                .entered_order
                .expect("acquired Pool always has an entered_order");
            self.records.insert(pool.clone(), record);
            self.run.state = RunState::Running;
            if reacquiring {
                self.pools
                    .insert(pool, PoolState::Held { reacquiring: true });
            } else {
                self.pools
                    .insert(pool, PoolState::Starting { entered_order });
            }
        }
        Ok(())
    }

    /// Settles a `within` call once `fn` finishes, releasing its Pool place when `mode` holds one.
    async fn end_pool(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
        error: Option<Thrown>,
        mode: PoolEndMode,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let now = self.host.now();
        let done = error.is_none();
        let made_progress = done && mode == PoolEndMode::Live;
        let release_place = matches!(mode, PoolEndMode::Live | PoolEndMode::Reacquired);
        let outcome = match error {
            None => CallOutcome::Done { value: None },
            Some(Thrown { error, calls, .. }) => CallOutcome::Failed {
                error,
                calls,
                retry: false,
            },
        };
        let mut record = self.records[&name].clone();
        let settled_order = self.next_order;
        record.settled = Some(Settled {
            order: settled_order,
            at: now,
            outcome: outcome.clone(),
        });
        let journaled = record.clone();
        let wake = self
            .commit(move |tx, run| {
                let wake = if release_place {
                    release_pool_place(tx, &journaled.name, &run.id, &journaled.name)?
                } else {
                    Vec::new()
                };
                tx.put_call(&run.id, &journaled)?;
                ensure_running_progress(tx, run, now, made_progress)?;
                Ok(wake)
            })
            .await?;
        self.run.state = RunState::Running;
        self.next_order += 1;
        self.records.insert(name.clone(), record);
        self.note_seen_order(settled_order);
        if made_progress {
            self.finished.insert(name.clone());
        } else if !done && self.has_other_open_calls() {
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
        let settled_order = self.next_order;
        record.settled = Some(Settled {
            order: settled_order,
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
                ensure_running_progress(tx, run, now, true)?;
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
        self.note_seen_order(settled_order);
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
                ensure_running(tx, run, now)?;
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
        let settled_order = self.next_order;
        record.settled = Some(Settled {
            order: settled_order,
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
            // Another Run took or deleted a start key, or modified a Store entry this Step read
            // in `update()`, so this attempt's result can't be used.
            let mut requests = js
                .deliver(Event::GiveUpAttempt { name: name.clone() })
                .await?;
            requests.extend(self.start_attempt(js, name).await?);
            return Ok(requests);
        };
        self.next_order += 1;
        self.records.insert(name.clone(), record);
        self.note_seen_order(settled_order);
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

    /// Takes the next call in `self.called` that isn't waiting on an enclosing Pool acquisition or
    /// on an in-flight top-level (`onEnd`) host call while an open settled Pool is replaying or
    /// reacquiring.
    ///
    /// Also skips already-settled non-retry calls defensively so deferred recorded events are
    /// never executed live.
    fn next_runnable_call(&mut self) -> Option<String> {
        if self.top_level_host_call_pool_order_barrier().is_some() {
            return None;
        }
        let index = self.called.iter().position(|name| {
            if self.is_blocked_by_waiting_pool(name) || self.blocked_by_top_level_host_call(name) {
                return false;
            }
            self.records
                .get(name)
                .is_none_or(|call| call.settled.is_none() || failed(call, true))
        })?;
        self.called.remove(index)
    }

    /// Takes the next non-Pool call that the code made and that the last pause marked to run
    /// again, deferring calls while an in-flight top-level (`onEnd`) host call keeps an open
    /// settled Pool's order barrier active or while an enclosing replaying Pool settled earlier so
    /// replay closes that Pool first.
    ///
    /// Retried `within` Pools are scheduled by [`Self::next_recorded`] at their recorded
    /// `entered_order` so concurrent siblings replay in the same order.
    fn next_retry(&mut self) -> Option<String> {
        if self.top_level_host_call_pool_order_barrier().is_some() {
            return None;
        }
        let index = self.called.iter().position(|name| {
            !self.is_blocked_by_waiting_pool(name)
                && !self.should_defer_retry(name)
                && !matches!(
                    self.made.get(name).map(|m| m.spec),
                    Some(CallSpec::Pool { .. })
                )
                && self
                    .records
                    .get(name)
                    .is_some_and(|call| failed(call, true))
        })?;
        self.called.remove(index)
    }

    /// Takes the next journaled event to replay: settled calls, settled `within` Pool entries and
    /// exits, retried `within` Pools, and unsettled `within` Pools that already acquired their
    /// place before a restart, ordered by their recorded sequence number so replay reproduces exact
    /// `after` keys and continuation order.
    fn next_recorded(&mut self) -> Option<Recorded> {
        enum Candidate {
            Call(usize, u64),
            PoolReplayStart(usize, u64),
            PoolLiveStart(usize, u64),
            PoolAcquiredStart(String, u64),
            PoolEnd(String, u64),
        }
        impl Candidate {
            fn order(&self) -> u64 {
                match self {
                    Self::Call(_, o)
                    | Self::PoolReplayStart(_, o)
                    | Self::PoolLiveStart(_, o)
                    | Self::PoolAcquiredStart(_, o)
                    | Self::PoolEnd(_, o) => *o,
                }
            }
        }

        let barrier = self.top_level_host_call_pool_order_barrier();
        let mut best: Option<Candidate> = None;
        let mut consider = |candidate: Candidate| {
            if barrier.is_some_and(|min| candidate.order() >= min) {
                return;
            }
            if best.as_ref().is_none_or(|b| candidate.order() < b.order()) {
                best = Some(candidate);
            }
        };

        for (index, name) in self.called.iter().enumerate() {
            let Some(call) = self.records.get(name) else {
                continue;
            };
            let is_pool = matches!(
                self.made.get(name).map(|m| m.spec),
                Some(CallSpec::Pool { .. })
            );
            let retry = failed(call, true);
            if retry || call.settled.is_none() {
                if is_pool
                    && !self.upgrading
                    && !self.is_blocked_by_waiting_pool(name)
                    && (retry || call.entered_order.is_some())
                    && !(retry && self.should_defer_retry(name))
                    // `barrier` defers candidates at or after any open settled Pool's
                    // `settled.order`; also defer enclosed unsettled held Pools whose earlier
                    // `entered_order` would still run during an enclosing `onEnd` host call.
                    && !self.blocked_by_top_level_host_call(name)
                {
                    let order = self.pool_live_start_order(name, call);
                    consider(Candidate::PoolLiveStart(index, order));
                }
                continue;
            }
            if let Some(settled) = call.settled.as_ref() {
                if is_pool {
                    consider(Candidate::PoolReplayStart(
                        index,
                        call.entered_order.unwrap_or(settled.order),
                    ));
                } else {
                    consider(Candidate::Call(index, settled.order));
                }
            }
        }
        for (name, state) in &self.pools {
            match state {
                PoolState::Replaying { ended: true } => {
                    if let Some(settled) = self.records.get(name).and_then(|c| c.settled.as_ref()) {
                        consider(Candidate::PoolEnd(name.clone(), settled.order));
                    }
                }
                PoolState::Starting { entered_order } if !self.upgrading => {
                    consider(Candidate::PoolAcquiredStart(name.clone(), *entered_order));
                }
                _ => {}
            }
        }

        match best? {
            Candidate::Call(index, _) => {
                let name = self.called.remove(index)?;
                let outcome = self.records[&name].settled.as_ref()?.outcome.clone();
                Some(Recorded::Call(name, outcome))
            }
            Candidate::PoolReplayStart(index, _) => {
                Some(Recorded::PoolReplayStart(self.called.remove(index)?))
            }
            Candidate::PoolLiveStart(index, _) => {
                Some(Recorded::PoolLiveStart(self.called.remove(index)?))
            }
            Candidate::PoolAcquiredStart(name, entered) => {
                Some(Recorded::PoolAcquiredStart(name, entered))
            }
            Candidate::PoolEnd(name, _) => Some(Recorded::PoolEnd(name)),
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
        self.metadata.updated_live.insert(change.field());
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
        if self.recorder.has_unsaved() || self.run.state != RunState::Running {
            let now = self.host.now();
            self.commit(move |tx, run| ensure_running(tx, run, now))
                .await?;
            self.run.state = RunState::Running;
        }
        let answer = self.answer(step.as_deref(), call).await?;
        self.open_host_calls += 1;
        if let Some(step) = &step {
            *self.host_calls_of.entry(step.clone()).or_default() += 1;
        } else {
            self.open_top_level_host_calls += 1;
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
            HostCall::ReadEntryVersioned { key } => {
                let writes = self.writes_of(step);
                let local_version = written_entry_count(writes, &key);
                if let Some(written) = written_entry(writes, &key) {
                    let snapshot = EntrySnapshot {
                        found: written.is_some(),
                        value: written,
                        expected: None,
                        local_version,
                    };
                    let payload =
                        serde_json::to_value(snapshot).expect("EntrySnapshot is plain JSON data");
                    return Ok(Box::pin(ready(Ok(Answer::Value(Some(payload))))));
                }
                Box::pin(async move {
                    let (entry, revision) = host
                        .transact(move |tx| Ok((tx.store_entry(&key)?, tx.store_revision(&key)?)))
                        .await
                        .map_err(CallFailure::Journal)?;
                    let snapshot = EntrySnapshot {
                        found: entry.is_some(),
                        expected: Some(EntryVersion {
                            exists: entry.is_some(),
                            revision,
                        }),
                        value: entry.map(|entry| entry.value),
                        local_version,
                    };
                    let payload =
                        serde_json::to_value(snapshot).expect("EntrySnapshot is plain JSON data");
                    Ok(Answer::Value(Some(payload)))
                })
            }
            HostCall::ReadEntries { prefix } => {
                let writes = self.writes_of(step).to_vec();
                Box::pin(async move {
                    let entries = host
                        .transact(move |tx| list_store_entries_with_writes(tx, &prefix, &writes))
                        .await
                        .map_err(CallFailure::Journal)?;
                    let list: Vec<Value> = entries
                        .into_iter()
                        .map(|(key, value)| json!({ "key": key, "value": value }))
                        .collect();
                    Ok(Answer::Value(Some(Value::Array(list))))
                })
            }
            HostCall::SetEntry { key, value } => {
                self.write(
                    step,
                    StepWrite::SetEntry {
                        key,
                        value,
                        expected: None,
                    },
                )
                .await?;
                Box::pin(ready(Ok(Answer::Value(None))))
            }
            HostCall::UpdateEntry {
                key,
                value,
                expected,
                local_version,
            } => {
                if step.is_some()
                    && written_entry_count(self.writes_of(step), &key) != local_version
                {
                    return Ok(Box::pin(ready(Ok(Answer::Value(Some(json!(false)))))));
                }
                let committed = self
                    .write(
                        step,
                        StepWrite::SetEntry {
                            key,
                            value,
                            expected,
                        },
                    )
                    .await?;
                Box::pin(ready(Ok(Answer::Value(Some(json!(committed))))))
            }
            HostCall::RemoveEntry { key } => {
                self.write(step, StepWrite::RemoveEntry { key }).await?;
                Box::pin(ready(Ok(Answer::Value(None))))
            }
            HostCall::Start {
                workflow,
                key,
                payload,
                subject,
            } => {
                if let Some(existing) = started(self.writes_of(step)).find(|other| {
                    other.workflow == workflow && other.key.as_deref() == Some(key.as_str())
                }) {
                    return Ok(Box::pin(ready(Ok(Answer::Value(Some(json!(existing.id)))))));
                }
                let folder = host.workflows();
                let target = newest_workflow(&folder, &workflow);
                Box::pin(async move {
                    match key_status_of(&*host, &workflow, Some(&key))
                        .await
                        .map_err(CallFailure::Journal)?
                    {
                        KeyStatus::Existing(id) => Ok(Answer::Value(Some(json!(id)))),
                        KeyStatus::Deleted => Err(CallFailure::DeletedKey { workflow, key }),
                        KeyStatus::Free => {
                            let Some(target) = target else {
                                return Err(CallFailure::Host(HostError::new(format!(
                                    "there is no workflow named '{workflow}'"
                                ))));
                            };
                            if let Err(mismatches) =
                                validate_payload(target.payload.as_ref(), &payload)
                            {
                                let message = format_payload_error(&workflow, &mismatches);
                                return Err(CallFailure::Host(HostError::new(message)));
                            }
                            let new = NewRun {
                                id: host.new_run_id(),
                                workflow,
                                key: Some(key),
                                payload,
                                subject,
                            };
                            let run = Box::new(new_run(new, &target.source, host.now()));
                            Ok(Answer::Start {
                                existing: None,
                                run,
                                target: Box::new(target),
                            })
                        }
                    }
                })
            }
            HostCall::Runs { filter } => {
                let writes = self.writes_of(step).to_vec();
                let now = host.now();
                Box::pin(async move {
                    let runs = host
                        .transact(move |tx| list_runs_with_writes(tx, &filter, &writes, now))
                        .await
                        .map_err(CallFailure::Journal)?;
                    let summaries: Vec<RunSummary> =
                        runs.iter().map(RunSummary::from_run).collect();
                    let value =
                        serde_json::to_value(summaries).expect("RunSummary is plain JSON data");
                    Ok(Answer::Value(Some(value)))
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
    ) -> Result<Result<Option<Value>, HostCallError>, Halt<H::JournalError>> {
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
                loop {
                    let start = StepWrite::Start {
                        run: run.clone(),
                        target: target.clone(),
                    };
                    if self.write(step, start).await? {
                        return Ok(Ok(Some(json!(run.id))));
                    }
                    // Another Run took or deleted the key in the meantime.
                    match key_status_of(&*self.host, &run.workflow, run.key.as_deref())
                        .await
                        .map_err(|err| Halt::Broken(RunError::Journal(err)))?
                    {
                        KeyStatus::Existing(id) => return Ok(Ok(Some(json!(id)))),
                        KeyStatus::Deleted => {
                            return Ok(Err(HostCallError::DeletedKey {
                                workflow: run.workflow,
                                key: run.key.expect("start() always supplies a key"),
                            }));
                        }
                        KeyStatus::Free => {}
                    }
                }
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

        // Release any unsettled Pools' `entered_order` too, because pausing releases all Pool places
        // and the next resume must re-queue rather than replaying an old entry position.
        let mut reset_pools = Vec::new();
        for record in self.records.values() {
            if record.kind == CallKind::Pool
                && record.settled.is_none()
                && record.entered_order.is_some()
            {
                let mut cleared = record.clone();
                cleared.entered_order = None;
                reset_pools.push(cleared);
            }
        }

        // A call that runs again didn't get the Run any further. A `within` Pool wrapping a
        // `late_step` isn't independent forward progress beyond that late failure.
        let late_pools: BTreeSet<&str> = thrown
            .late_step
            .as_deref()
            .and_then(|late| self.made.get(late))
            .into_iter()
            .flat_map(|made| made.pools.iter().map(String::as_str))
            .collect();
        let further = self
            .finished
            .iter()
            .any(|name| !culprits.contains(name) && !late_pools.contains(name.as_str()));
        let used = if further { 0 } else { self.run.resumes };
        let waits = self.resume_after.take();
        let waits = waits.unwrap_or_else(|| self.host.resume_after());
        let wait = usize::try_from(used).ok().and_then(|used| waits.get(used));
        let due_at = wait.map(|wait| after(self.host.now(), *wait));
        let (state, wake) = self
            .commit(move |tx, run| {
                remove_run_call_timers(tx, &run.id, false)?;
                // Keep releasing Pools on pause/hold (even when `stop_agents` failed) so a Run
                // waiting in Needs You cannot wedge a Pool or diverge from `concurrency` release.
                let mut wake = release_run_pools(tx, &run.id, false)?;
                merge_wake(
                    &mut wake,
                    release_run_concurrency(tx, &run.workflow, &run.id, false)?,
                );
                for record in &reset_pools {
                    tx.put_call(&run.id, record)?;
                }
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
        let unclear = !self.names_non_pool_call(&found)
            || found.iter().any(|name| self.retried.contains(name));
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

    /// Whether `initial` reaches at least one non-Pool call directly or transitively through
    /// `CallKind::Pool` records' failed `calls`. A `within` Pool whose `fn` threw an error without
    /// attributing an inner Step is treated like an unattributed body error.
    fn names_non_pool_call(&self, initial: &[String]) -> bool {
        let mut seen = BTreeSet::new();
        let mut stack: Vec<&str> = initial.iter().map(String::as_str).collect();
        while let Some(name) = stack.pop() {
            if !seen.insert(name) {
                continue;
            }
            let Some(call) = self.records.get(name) else {
                continue;
            };
            if call.kind != CallKind::Pool {
                return true;
            }
            if let Some(CallOutcome::Failed { calls, .. }) =
                call.settled.as_ref().map(|end| &end.outcome)
            {
                stack.extend(calls.iter().map(String::as_str));
            }
        }
        false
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

/// Snapshot returned to JS `store.entry().update()` for optimistic compare-and-set.
#[derive(Serialize)]
struct EntrySnapshot {
    found: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<Value>,
    expected: Option<EntryVersion>,
    #[serde(rename = "localVersion")]
    local_version: usize,
}

/// Whether a `(workflow, key)` pair is free, held by an existing Run, or retired by a deleted
/// Run's receipt.
enum KeyStatus {
    Free,
    Existing(RunId),
    Deleted,
}

async fn key_status_of<H: WorkflowHost>(
    host: &H,
    workflow: &str,
    key: Option<&str>,
) -> Result<KeyStatus, H::JournalError> {
    let workflow = workflow.to_owned();
    let key = key.map(str::to_owned);
    host.transact(move |tx| {
        let Some(key) = key else {
            return Ok(KeyStatus::Free);
        };
        if let Some(existing) = tx.run_by_key(&workflow, &key)? {
            return Ok(KeyStatus::Existing(existing.id));
        }
        if tx.deleted_key_receipt(&workflow, &key)?.is_some() {
            return Ok(KeyStatus::Deleted);
        }
        Ok(KeyStatus::Free)
    })
    .await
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
