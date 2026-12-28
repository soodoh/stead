//! Running Runs: the loop that advances a Run's code, records what it does, and replays it.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::pin::Pin;
use std::rc::Rc;

use futures_util::stream::{FuturesUnordered, StreamExt};
use serde_json::Value;

use crate::console::{ConsoleCapture, ConsoleLevel, ConsoleLog};
use crate::host::{HostError, WorkflowHost};
use crate::journal::{
    CallKind, CallOutcome, CallRecord, ClockKey, ClockRead, ClockSource, JournalStore, Settled,
    VersionSource,
};
use crate::js::{EngineError, Event, HostCall, JsError, JsRun, Request, RunObserver, Thrown};
use crate::load::{LoadedFolder, PinnedModules};
use crate::run::{NewRun, Run, RunId, RunState};
use crate::version::VersionHash;

/// Runs Workflows on a [`WorkflowHost`].
pub struct Engine<H> {
    host: Rc<H>,
    live: RefCell<BTreeSet<RunId>>,
}

/// Why the engine couldn't start or drive a Run. An error in a workflow isn't one of these: it
/// pauses the Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunError<E> {
    /// The database failed. The Run stays as its last commit left it.
    Journal(E),
    /// The folder has no Workflow with this name.
    UnknownWorkflow(String),
    /// There is no Run with this id.
    UnknownRun(RunId),
    /// The journal has no source for the Run's version.
    UnknownVersion(VersionHash),
    /// The Run is over.
    Finished(RunState),
    /// The Run has a live context already.
    Live(RunId),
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
            Self::Live(id) => write!(f, "Run '{id}' is running already"),
        }
    }
}

impl<E: Error + 'static> Error for RunError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Journal(err) => Some(err),
            _ => None,
        }
    }
}

impl<H: WorkflowHost + 'static> Engine<H> {
    /// Creates an engine with no live Runs.
    pub fn new(host: Rc<H>) -> Self {
        Self {
            host,
            live: RefCell::default(),
        }
    }

    /// Records a new Run of a loaded Workflow, pinned to its current version, and returns its id.
    /// [`Self::drive`] then runs it.
    ///
    /// If a Run of that Workflow has the key already, this returns that Run's id instead.
    pub async fn start(
        &self,
        folder: &LoadedFolder,
        new: NewRun,
    ) -> Result<RunId, RunError<H::JournalError>> {
        let registered = folder
            .workflow(&new.workflow)
            .ok_or_else(|| RunError::UnknownWorkflow(new.workflow.clone()))?;
        let entry = folder
            .entry(&registered.entry_path)
            .expect("a registered Workflow's entry point is loaded");
        let source = VersionSource {
            version: entry.version.clone(),
            entry_path: entry.path.clone(),
            sources: entry.sources.clone(),
        };
        let run = Run {
            id: new.id,
            workflow: new.workflow,
            key: new.key,
            version: entry.version.clone(),
            payload: new.payload,
            title: None,
            tags: Vec::new(),
            subject: None,
            state: RunState::Running,
            result: None,
            error: None,
            created_at: self.host.now(),
            started_at: None,
            finished_at: None,
        };
        self.host
            .transact(move |tx| {
                if let Some(key) = &run.key
                    && let Some(existing) = tx.run_by_key(&run.workflow, key)?
                {
                    return Ok(existing.id);
                }
                tx.put_version(&source)?;
                tx.put_run(&run)?;
                Ok(run.id)
            })
            .await
            .map_err(RunError::Journal)
    }

    /// Runs an unfinished Run until it finishes or pauses, and returns the state it is then in.
    ///
    /// The future holds the Run's live JavaScript context, which stays in place between durable
    /// calls. Dropping the future drops the context. Driving the Run again then replays it from the
    /// top: a durable call that has a result returns it, and one that was cut off runs again. The
    /// same happens to a Run that was paused, or moved to another version.
    ///
    /// If another transaction takes the Run out of [`RunState::Running`], such as by cancelling it,
    /// this records nothing more and returns the new state at the Run's next write.
    pub async fn drive(&self, id: &RunId) -> Result<RunState, RunError<H::JournalError>> {
        let _live = self.claim(id)?;
        let now = self.host.now();
        let loaded = self
            .host
            .transact({
                let id = id.clone();
                move |tx| Loaded::begin(tx, id, now)
            })
            .await
            .map_err(RunError::Journal)??;

        let recorder = Rc::new(Recorder::new(Rc::clone(&self.host), loaded.clock));
        let mut drive = Drive {
            host: Rc::clone(&self.host),
            run: loaded.run,
            recorder,
            retried: loaded
                .calls
                .iter()
                .filter(|call| failed(call, true))
                .map(|call| call.name.clone())
                .collect(),
            next_order: loaded
                .calls
                .iter()
                .filter_map(order)
                .max()
                .map_or(0, |n| n + 1),
            records: loaded
                .calls
                .into_iter()
                .map(|call| (call.name.clone(), call))
                .collect(),
            called: VecDeque::new(),
            running: BTreeSet::new(),
            ending: Vec::new(),
            host_calls_of: BTreeMap::new(),
            calls: BTreeSet::new(),
            on_end_called_host: false,
            failed_beside_others: BTreeSet::new(),
            host_calls: FuturesUnordered::new(),
        };
        let ended = match drive.execute(loaded.source).await {
            Ok(result) => drive.complete(result).await,
            Err(Halt::Failed(error)) => drive.pause(*error).await,
            Err(halt) => Err(halt),
        };
        match ended {
            Ok(state) | Err(Halt::Moved(state)) => Ok(state),
            Err(Halt::Broken(error)) => Err(error),
            Err(Halt::Failed(_)) => unreachable!("only the workflow's code fails"),
        }
    }

    fn claim(&self, id: &RunId) -> Result<Claim<'_>, RunError<H::JournalError>> {
        if !self.live.borrow_mut().insert(id.clone()) {
            return Err(RunError::Live(id.clone()));
        }
        Ok(Claim {
            live: &self.live,
            id: id.clone(),
        })
    }
}

/// Keeps a Run from being driven twice at once.
struct Claim<'a> {
    live: &'a RefCell<BTreeSet<RunId>>,
    id: RunId,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.live.borrow_mut().remove(&self.id);
    }
}

/// What a Run needs from the journal to run.
struct Loaded {
    run: Run,
    source: VersionSource,
    calls: Vec<CallRecord>,
    clock: Vec<ClockRead>,
}

impl Loaded {
    fn begin<S: JournalStore>(
        tx: &mut S,
        id: RunId,
        now: i64,
    ) -> Result<Result<Self, RunError<S::Error>>, S::Error> {
        let Some(mut run) = tx.run(&id)? else {
            return Ok(Err(RunError::UnknownRun(id)));
        };
        if run.state.is_finished() {
            return Ok(Err(RunError::Finished(run.state)));
        }
        let Some(source) = tx.version(&run.version)? else {
            return Ok(Err(RunError::UnknownVersion(run.version)));
        };
        run.state = RunState::Running;
        run.error = None;
        run.started_at.get_or_insert(now);
        tx.put_run(&run)?;
        Ok(Ok(Self {
            calls: tx.calls(&id)?,
            clock: tx.clock_reads(&id)?,
            run,
            source,
        }))
    }
}

fn order(call: &CallRecord) -> Option<u64> {
    call.settled.as_ref().map(|settled| settled.order)
}

fn is_failure(call: &CallRecord) -> bool {
    failed(call, true) || failed(call, false)
}

/// Whether a call ended with a failure that a replay runs again (`retry`) or throws again.
fn failed(call: &CallRecord, retry: bool) -> bool {
    call.settled.as_ref().is_some_and(|settled| {
        matches!(settled.outcome, CallOutcome::Failed { retry: again, .. } if again == retry)
    })
}

/// Why a Run stopped before its end.
enum Halt<E> {
    /// Its code threw.
    Failed(Box<Thrown>),
    /// Someone else changed its state.
    Moved(RunState),
    /// The engine can't go on.
    Broken(RunError<E>),
}

impl<E> From<EngineError> for Halt<E> {
    fn from(err: EngineError) -> Self {
        Self::Failed(Box::new(JsError::from(err).into()))
    }
}

type HostCallFuture = Pin<Box<dyn Future<Output = EndedHostCall>>>;

struct EndedHostCall {
    id: u32,
    /// The Step that made it.
    step: Option<String>,
    result: Result<Value, HostError>,
}

type CodeResult = Result<Option<Value>, Thrown>;

/// One drive of a Run, from its top to where it stops.
struct Drive<H: WorkflowHost> {
    host: Rc<H>,
    run: Run,
    recorder: Rc<Recorder<H>>,
    /// Every durable call in the journal.
    records: BTreeMap<String, CallRecord>,
    next_order: u64,
    /// The durable calls the code made that haven't started or been answered, in order.
    called: VecDeque<String>,
    /// The Steps whose functions run.
    running: BTreeSet<String>,
    /// The Steps whose functions ended, in that order, until their host calls have ended, too.
    ending: Vec<(String, CodeResult)>,
    host_calls: FuturesUnordered<HostCallFuture>,
    /// How many host calls each Step waits for.
    host_calls_of: BTreeMap<String, usize>,
    /// The durable calls the body made, or `onEnd` once that runs.
    calls: BTreeSet<String>,
    /// Whether `onEnd` has made a host call outside a Step.
    on_end_called_host: bool,
    /// The calls whose failures the last pause marked to run again.
    retried: BTreeSet<String>,
    /// The calls that failed while others that the code had made were still open.
    failed_beside_others: BTreeSet<String>,
}

impl<H: WorkflowHost + 'static> Drive<H> {
    async fn execute(
        &mut self,
        source: VersionSource,
    ) -> Result<Option<Value>, Halt<H::JournalError>> {
        let modules = Rc::new(RefCell::new(PinnedModules::new(source.sources)));
        let observer: Rc<dyn RunObserver> = self.recorder.clone();
        let js = JsRun::open(&source.entry_path, &self.run.workflow, modules, observer).await?;

        let result = self
            .run_code(
                &js,
                Event::StartBody {
                    payload: self.run.payload.clone(),
                    id: self.run.id.clone(),
                    key: self.run.key.clone(),
                },
            )
            .await?;
        self.run_code(
            &js,
            Event::StartOnEnd {
                payload: self.run.payload.clone(),
                id: self.run.id.clone(),
            },
        )
        .await?;
        Ok(result)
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
    ) -> Result<Option<Value>, Halt<H::JournalError>> {
        self.calls.clear();
        let mut inbox = VecDeque::from(js.deliver(start).await?);
        let mut ended: Option<CodeResult> = None;
        loop {
            if let Some(request) = inbox.pop_front() {
                match request {
                    Request::Call { name } => {
                        self.calls.insert(name.clone());
                        self.called.push_back(name);
                    }
                    Request::HostCall { id, step, call } => self.call_host(id, step, call).await?,
                    Request::StepEnded { name, result } => self.ending.push((name, result)),
                    Request::CodeEnded(outcome) => ended = Some(outcome),
                }
                continue;
            }

            let code_failed = matches!(ended, Some(Err(_)));
            if !code_failed {
                // A result from the journal may end the code, so the calls to retry start first.
                if let Some(name) = self.next_retry() {
                    inbox.extend(self.start_step(js, name).await?);
                    continue;
                }
                // It comes before what ends now, as it does in the journal's order.
                if let Some((name, outcome)) = self.next_recorded() {
                    inbox.extend(self.settle(js, name, outcome).await?);
                    continue;
                }
            }

            if let Some((name, result)) = self.next_ended_step(js).await? {
                // After the code failed, nothing in it can still handle this failure.
                let outcome = self.record_end(&name, result, code_failed).await?;
                inbox.extend(self.settle(js, name, outcome).await?);
                continue;
            }

            // What runs still finishes, whether or not the code waited for it.
            let at_rest = self.running.is_empty() && self.host_calls.is_empty();
            match &ended {
                // No other call starts after an error.
                Some(Err(thrown)) => {
                    if at_rest {
                        return Err(Halt::Failed(Box::new(thrown.clone())));
                    }
                }
                Some(Ok(value)) if at_rest && self.called.is_empty() => {
                    inbox.extend(js.end_with_unhandled().await?);
                    if inbox.is_empty() {
                        return Ok(value.clone());
                    }
                    continue;
                }
                _ => {
                    if let Some(name) = self.called.pop_front() {
                        inbox.extend(self.start_step(js, name).await?);
                        continue;
                    }
                }
            }

            let Some(EndedHostCall { id, step, result }) = self.host_calls.next().await else {
                if let Some(Err(thrown)) = ended {
                    return Err(Halt::Failed(Box::new(thrown)));
                }
                // An error that got lost says more than that the code is stuck.
                inbox.extend(js.end_with_unhandled().await?);
                if inbox.is_empty() {
                    let stuck = "the workflow waits for a promise that nothing can settle";
                    return Err(Halt::Failed(Box::new(JsError::without_stack(stuck).into())));
                }
                continue;
            };
            if let Some(step) = step {
                *self.host_calls_of.entry(step).or_default() -= 1;
            }
            let result = result.map_err(|err| err.message);
            inbox.extend(js.deliver(Event::SettleHostCall { id, result }).await?);
        }
    }

    /// Runs a Step's function.
    async fn start_step(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        self.record_start(&name).await?;
        Ok(js.deliver(Event::StartStep { name }).await?)
    }

    /// Hands the code the end of a durable call.
    async fn settle(
        &mut self,
        js: &JsRun<PinnedModules>,
        name: String,
        outcome: CallOutcome,
    ) -> Result<Vec<Request>, Halt<H::JournalError>> {
        let others = !self.called.is_empty() || !self.running.is_empty();
        if others && matches!(outcome, CallOutcome::Failed { .. }) {
            self.failed_beside_others.insert(name.clone());
        }
        Ok(js.deliver(Event::SettleCall { name, outcome }).await?)
    }

    /// Takes the next call that the code made and that the last pause marked to run again.
    fn next_retry(&mut self) -> Option<String> {
        let index = self.called.iter().position(|name| {
            let record = self.records.get(name);
            record.is_some_and(|call| failed(call, true))
        })?;
        self.called.remove(index)
    }

    /// Takes the call to answer from the journal next: of those the code made, the one that ended
    /// first. [`Self::next_retry`] has taken the calls to run again.
    fn next_recorded(&mut self) -> Option<(String, CallOutcome)> {
        let (index, settled) = self
            .called
            .iter()
            .enumerate()
            .filter_map(|(index, name)| Some((index, self.records.get(name)?.settled.as_ref()?)))
            .min_by_key(|(_, settled)| settled.order)?;
        let outcome = settled.outcome.clone();
        Some((self.called.remove(index)?, outcome))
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

    async fn call_host(
        &mut self,
        id: u32,
        step: Option<String>,
        call: HostCall,
    ) -> Result<(), Halt<H::JournalError>> {
        if self.recorder.has_unsaved() {
            self.commit(|_, _| Ok(())).await?;
        }
        match &step {
            Some(step) => *self.host_calls_of.entry(step.clone()).or_default() += 1,
            None => self.on_end_called_host = true,
        }
        let host = Rc::clone(&self.host);
        self.host_calls.push(Box::pin(async move {
            let result = match call {
                HostCall::Exec(request) => host.exec(request).await.map(|output| {
                    serde_json::to_value(output).expect("an exec result is plain data")
                }),
            };
            EndedHostCall { id, step, result }
        }));
        Ok(())
    }

    async fn record_start(&mut self, name: &str) -> Result<(), Halt<H::JournalError>> {
        let record = CallRecord {
            name: name.to_owned(),
            kind: CallKind::Step,
            started_at: self.host.now(),
            settled: None,
            console: ConsoleLog::default(),
        };
        self.running.insert(name.to_owned());
        self.record_call(record).await
    }

    async fn record_end(
        &mut self,
        name: &str,
        result: CodeResult,
        retry: bool,
    ) -> Result<CallOutcome, Halt<H::JournalError>> {
        self.running.remove(name);
        let outcome = match result {
            Ok(value) => CallOutcome::Done { value },
            Err(Thrown { error, calls, .. }) => CallOutcome::Failed {
                error,
                calls,
                retry,
            },
        };
        let mut record = self.records[name].clone();
        record.console = self.recorder.take_console(name);
        record.settled = Some(Settled {
            order: self.next_order,
            at: self.host.now(),
            outcome: outcome.clone(),
        });
        self.next_order += 1;
        self.record_call(record).await?;
        Ok(outcome)
    }

    async fn record_call(&mut self, record: CallRecord) -> Result<(), Halt<H::JournalError>> {
        self.records.insert(record.name.clone(), record.clone());
        self.commit(move |tx, run| tx.put_call(&run.id, &record))
            .await?;
        Ok(())
    }

    async fn complete(&mut self, result: Option<Value>) -> Result<RunState, Halt<H::JournalError>> {
        let now = self.host.now();
        self.commit(move |tx, run| {
            run.state = RunState::Completed;
            run.result = result;
            run.finished_at = Some(now);
            tx.put_run(run)
        })
        .await
    }

    /// Pauses the Run, and has the calls that failed it run again when the Run resumes.
    async fn pause(&mut self, thrown: Thrown) -> Result<RunState, Halt<H::JournalError>> {
        let mut again = Vec::new();
        for name in self.culprits(&thrown) {
            let mut record = self.records[&name].clone();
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
        self.commit(move |tx, run| {
            for record in &again {
                tx.put_call(&run.id, record)?;
                // They were read after the failure, which is before the retry ends.
                tx.remove_clock_reads(&run.id, &record.name)?;
            }
            run.state = RunState::Paused;
            run.error = Some(thrown.error);
            tx.put_run(run)
        })
        .await
    }

    /// The calls to run again after an error: those it came from, and the failed calls whose errors
    /// those failed with. A call that returned is only one of them if it is the error's
    /// [`late_step`](Thrown::late_step).
    ///
    /// A failure that the workflow handled stays, because later calls may depend on it. There are
    /// three cases where that can't be told, and it runs again, too:
    ///
    /// - The error names no call, so any failure can be behind it. For an error in `onEnd`, that is
    ///   any failure in `onEnd`, or in the body if `onEnd` made no durable call and no host call.
    /// - A call it names has failed again after a retry. That call may depend on a failure that was
    ///   handled, and would then fail the same way for ever.
    /// - The failure came after that of a call to run again, which had others beside it. The
    ///   journal would hand it to the code before the retry ends, and the code may fail with it.
    ///
    /// If `onEnd` made a call of its own, its error may be about that call, such as a clean-up
    /// command that exited with an error. The failures that the body handled then stay, even when
    /// the error is about one of them and has only its message, and even when a Step in `onEnd`
    /// fails again because of one. Such a Run pauses the same way until its source changes. An
    /// error that has the body's failure as its `cause` names it, so that one does run again.
    fn culprits(&self, thrown: &Thrown) -> BTreeSet<String> {
        let mut found = thrown.calls.clone();
        found.extend(thrown.late_step.clone());
        let unclear = found.is_empty() || found.iter().any(|name| self.retried.contains(name));
        let failures = || self.records.values().filter(|call| is_failure(call));
        found.extend(
            failures()
                .filter(|call| self.calls.contains(&call.name) && (unclear || failed(call, true)))
                .map(|call| call.name.clone()),
        );
        if found.is_empty() && self.calls.is_empty() && !self.on_end_called_host {
            found.extend(failures().map(|call| call.name.clone()));
        }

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
    async fn commit(
        &self,
        work: impl for<'t> FnOnce(&mut H::Tx<'t>, &mut Run) -> Result<(), H::JournalError>
        + Send
        + 'static,
    ) -> Result<RunState, Halt<H::JournalError>> {
        let id = self.run.id.clone();
        let reads = self.recorder.take_unsaved();
        self.host
            .transact(move |tx| {
                let Some(mut run) = tx.run(&id)? else {
                    return Ok(Err(Halt::Broken(RunError::UnknownRun(id))));
                };
                if run.state != RunState::Running {
                    return Ok(Err(Halt::Moved(run.state)));
                }
                for read in &reads {
                    tx.put_clock_read(&id, read)?;
                }
                work(tx, &mut run)?;
                Ok(Ok(run.state))
            })
            .await
            .map_err(|err| Halt::Broken(RunError::Journal(err)))?
    }
}

/// Keeps what a Run's code reads and writes between commits: clock values until the next one, and
/// `console` output until its Step ends.
struct Recorder<H> {
    host: Rc<H>,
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
    fn new(host: Rc<H>, journaled: Vec<ClockRead>) -> Self {
        Self {
            host,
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

    fn take_console(&self, step: &str) -> ConsoleLog {
        let capture = self.consoles.borrow_mut().remove(step);
        capture.unwrap_or_default().log
    }
}

impl<H: WorkflowHost> RunObserver for Recorder<H> {
    fn read_journaled(&self, source: ClockSource, after: Option<String>) -> f64 {
        let mut clock = self.clock.borrow_mut();
        let reads = clock.reads.entry((source, after.clone())).or_default();
        let key = ClockKey {
            source,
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
