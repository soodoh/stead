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
use crate::js::{EngineError, Event, HostCall, JsError, JsRun, Request, RunObserver, Uncaught};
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
            host_calls: FuturesUnordered::new(),
        };
        let ended = match drive.execute(loaded.source).await {
            Ok(result) => drive.complete(result).await,
            Err(Halt::Failed(error)) => drive.pause(error).await,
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

/// Why a Run stopped before its end.
enum Halt<E> {
    /// Its code threw.
    Failed(Uncaught),
    /// Someone else changed its state.
    Moved(RunState),
    /// The engine can't go on.
    Broken(RunError<E>),
}

impl<E> From<EngineError> for Halt<E> {
    fn from(err: EngineError) -> Self {
        Self::Failed(JsError::from(err).into())
    }
}

type HostCallFuture = Pin<Box<dyn Future<Output = (u32, Result<Value, HostError>)>>>;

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
    host_calls: FuturesUnordered<HostCallFuture>,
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
        let mut inbox = VecDeque::from(js.deliver(start).await?);
        let mut ended: Option<Result<Option<Value>, Uncaught>> = None;
        loop {
            if let Some(request) = inbox.pop_front() {
                match request {
                    Request::Call { name } => self.called.push_back(name),
                    Request::HostCall { id, call } => self.call_host(id, call).await?,
                    Request::StepEnded { name, result } => {
                        // After the code failed, nothing in it can still handle this failure.
                        let retry = matches!(ended, Some(Err(_)));
                        let outcome = self.record_end(&name, result, retry).await?;
                        inbox.extend(js.deliver(Event::SettleCall { name, outcome }).await?);
                    }
                    Request::CodeEnded(Ok(value)) => ended = Some(Ok(value)),
                    Request::CodeEnded(Err(mut uncaught)) => {
                        if uncaught.calls.is_empty() {
                            uncaught.calls.extend(self.last_call_if_failed());
                        }
                        ended = Some(Err(uncaught));
                    }
                }
                continue;
            }

            // What runs still finishes, whether or not the code waited for it.
            let at_rest = self.running.is_empty() && self.host_calls.is_empty();
            match &ended {
                // No other call starts after an error.
                Some(Err(uncaught)) => {
                    if at_rest {
                        return Err(Halt::Failed(uncaught.clone()));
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
                    if let Some((name, outcome)) = self.next_recorded() {
                        inbox.extend(js.deliver(Event::SettleCall { name, outcome }).await?);
                        continue;
                    }
                    if let Some(name) = self.called.pop_front() {
                        self.record_start(&name).await?;
                        inbox.extend(js.deliver(Event::StartStep { name }).await?);
                        continue;
                    }
                }
            }

            let Some((id, result)) = self.host_calls.next().await else {
                let stuck = "the workflow waits for a promise that nothing can settle";
                return Err(Halt::Failed(match ended {
                    Some(Err(uncaught)) => uncaught,
                    _ => JsError::without_stack(stuck).into(),
                }));
            };
            let result = result.map_err(|err| err.message);
            inbox.extend(js.deliver(Event::SettleHostCall { id, result }).await?);
        }
    }

    /// Takes the call to answer from the journal next: of those the code made, the one that ended
    /// first.
    fn next_recorded(&mut self) -> Option<(String, CallOutcome)> {
        let (index, settled) = self
            .called
            .iter()
            .enumerate()
            .filter_map(|(index, name)| {
                let settled = self.records.get(name)?.settled.as_ref()?;
                let retry = matches!(settled.outcome, CallOutcome::Failed { retry: true, .. });
                (!retry).then_some((index, settled))
            })
            .min_by_key(|(_, settled)| settled.order)?;
        let outcome = settled.outcome.clone();
        Some((self.called.remove(index)?, outcome))
    }

    /// The durable call that ended last, if it failed. An error that names no call was likely made
    /// from that one's message.
    fn last_call_if_failed(&self) -> Option<String> {
        let last = self.records.values().max_by_key(|record| order(record))?;
        let outcome = &last.settled.as_ref()?.outcome;
        matches!(outcome, CallOutcome::Failed { .. }).then(|| last.name.clone())
    }

    async fn call_host(&self, id: u32, call: HostCall) -> Result<(), Halt<H::JournalError>> {
        if self.recorder.has_unsaved() {
            self.commit(|_, _| Ok(())).await?;
        }
        let host = Rc::clone(&self.host);
        self.host_calls.push(Box::pin(async move {
            let result = match call {
                HostCall::Exec(request) => host.exec(request).await.map(|output| {
                    serde_json::to_value(output).expect("an exec result is plain data")
                }),
            };
            (id, result)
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
        result: Result<Option<Value>, JsError>,
        retry: bool,
    ) -> Result<CallOutcome, Halt<H::JournalError>> {
        self.running.remove(name);
        let outcome = match result {
            Ok(value) => CallOutcome::Done { value },
            Err(error) => CallOutcome::Failed { error, retry },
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

    /// Pauses the Run, and has the calls that caused the error run again when the Run resumes. A
    /// failure that the workflow handled stays, because later calls may depend on it.
    async fn pause(&mut self, uncaught: Uncaught) -> Result<RunState, Halt<H::JournalError>> {
        let mut failed = Vec::new();
        for name in &uncaught.calls {
            let mut record = self.records[name].clone();
            if let Some(settled) = &mut record.settled
                && let CallOutcome::Failed { retry, .. } = &mut settled.outcome
            {
                *retry = true;
                failed.push(record);
            }
        }
        self.commit(move |tx, run| {
            for record in &failed {
                tx.put_call(&run.id, record)?;
            }
            run.state = RunState::Paused;
            run.error = Some(uncaught.error);
            tx.put_run(run)
        })
        .await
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
