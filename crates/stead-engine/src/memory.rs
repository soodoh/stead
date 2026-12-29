//! A host that keeps everything in memory, for tests of workflows and of the engine.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Poll, Waker};
use std::time::Duration;

use jiff::tz::TimeZone;

use crate::host::{ExecOutput, ExecRequest, HostError, WorkflowHost};
use crate::journal::{
    CallRecord, ClockKey, ClockRead, ConcurrencyPlace, DeletedKeyReceipt, JournalStore,
    MetadataUpdate, PoolPlace, StoreEntry, Timer, TimerTarget, VersionSource,
};
use crate::load::LoadedFolder;
use crate::run::{Run, RunId, RunsFilter};
use crate::version::VersionHash;

/// 2026-01-01T00:00:00Z, where a new host's clock stands.
const START: i64 = 1_767_225_600_000;

type ExecFuture = Pin<Box<dyn Future<Output = Result<ExecOutput, HostError>>>>;
type ExecScript = Box<dyn Fn(ExecRequest) -> ExecFuture>;

/// A [`WorkflowHost`] with no database, a clock that only moves when told to, the same random
/// numbers every time, and programs that are scripted.
///
/// What it stores survives dropping an [`Engine`](crate::Engine), so a new one on the same host
/// stands for a restarted Steady.
pub struct MemoryHost {
    journal: RefCell<MemoryTx>,
    now: Cell<i64>,
    time_zone: RefCell<TimeZone>,
    random: Cell<u64>,
    sleepers: RefCell<Vec<Waker>>,
    workflows: RefCell<Arc<LoadedFolder>>,
    started: Cell<u32>,
    woken: RefCell<Vec<RunId>>,
    stopped_agents: RefCell<Vec<RunId>>,
    exec: RefCell<ExecScript>,
    execs: RefCell<Vec<ExecRequest>>,
}

impl Default for MemoryHost {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryHost {
    /// Creates a host with nothing in its journal and no program scripted.
    pub fn new() -> Self {
        Self {
            journal: RefCell::default(),
            now: Cell::new(START),
            time_zone: RefCell::new(TimeZone::UTC),
            random: Cell::new(0),
            sleepers: RefCell::default(),
            workflows: RefCell::default(),
            started: Cell::new(0),
            woken: RefCell::default(),
            stopped_agents: RefCell::default(),
            exec: RefCell::new(Box::new(|request| {
                let message = format!("no script for exec '{}'", request.cmd);
                Box::pin(async move { Err(HostError::new(message)) })
            })),
            execs: RefCell::default(),
        }
    }

    /// Moves the clock forward, and wakes what waits for it.
    pub fn advance(&self, by: Duration) {
        let millis = i64::try_from(by.as_millis()).expect("a duration a test can wait");
        self.now.set(self.now.get() + millis);
        for sleeper in self.sleepers.take() {
            sleeper.wake();
        }
    }

    /// Makes `folder` the newest good set of Workflows.
    pub fn set_workflows(&self, folder: LoadedFolder) {
        self.workflows.replace(Arc::new(folder));
    }

    /// Sets the local time zone used to evaluate `daily` Triggers.
    pub fn set_time_zone(&self, time_zone: TimeZone) {
        self.time_zone.replace(time_zone);
    }

    /// The Runs that became ready to drive since this was last called, in order.
    pub fn take_woken(&self) -> Vec<RunId> {
        self.woken.take()
    }

    /// The Runs whose agents were stopped, in order.
    pub fn stopped_agents(&self) -> Vec<RunId> {
        self.stopped_agents.borrow().clone()
    }

    /// Answers every `exec` from now on with `script`. Its future can stay pending, like a program
    /// that hasn't ended.
    pub fn script_exec<F>(&self, script: impl Fn(ExecRequest) -> F + 'static)
    where
        F: Future<Output = Result<ExecOutput, HostError>> + 'static,
    {
        *self.exec.borrow_mut() = Box::new(move |request| Box::pin(script(request)));
    }

    /// Every program that was started, in order.
    pub fn execs(&self) -> Vec<ExecRequest> {
        self.execs.borrow().clone()
    }
}

impl WorkflowHost for MemoryHost {
    type JournalError = MemoryJournalError;
    type Tx<'t> = MemoryTx;

    async fn transact<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut MemoryTx) -> Result<T, MemoryJournalError> + Send + 'static,
    ) -> Result<T, MemoryJournalError> {
        let mut tx = self.journal.borrow().clone();
        let result = work(&mut tx)?;
        self.journal.replace(tx);
        Ok(result)
    }

    fn now(&self) -> i64 {
        self.now.get()
    }

    fn time_zone(&self) -> TimeZone {
        self.time_zone.borrow().clone()
    }

    async fn sleep_until(&self, due: i64) {
        poll_fn(|cx| {
            if self.now.get() >= due {
                return Poll::Ready(());
            }
            self.sleepers.borrow_mut().push(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }

    fn workflows(&self) -> Arc<LoadedFolder> {
        Arc::clone(&self.workflows.borrow())
    }

    fn new_run_id(&self) -> RunId {
        self.started.set(self.started.get() + 1);
        RunId::new(format!("started-{}", self.started.get()))
    }

    fn wake(&self, run: &RunId) {
        self.woken.borrow_mut().push(run.clone());
    }

    async fn stop_agents(&self, run: &RunId) -> Result<(), HostError> {
        self.stopped_agents.borrow_mut().push(run.clone());
        Ok(())
    }

    fn random(&self) -> f64 {
        // SplitMix64, with its top 53 bits as the fraction.
        let state = self.random.get().wrapping_add(0x9e37_79b9_7f4a_7c15);
        self.random.set(state);
        let mut bits = state;
        bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        bits ^= bits >> 31;
        (bits >> 11) as f64 / (1_u64 << 53) as f64
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput, HostError> {
        self.execs.borrow_mut().push(request.clone());
        let running = (self.exec.borrow())(request);
        running.await
    }
}

/// An error for a test to fail a [`MemoryHost`] transaction with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryJournalError(pub String);

impl fmt::Display for MemoryJournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for MemoryJournalError {}

/// A transaction of a [`MemoryHost`]: its own copy of the journal, which a commit puts in place.
#[derive(Debug, Clone, Default)]
pub struct MemoryTx {
    runs: BTreeMap<RunId, Run>,
    deleted_keys: BTreeMap<(String, String), DeletedKeyReceipt>,
    versions: BTreeMap<VersionHash, VersionSource>,
    calls: BTreeMap<RunId, BTreeMap<String, CallRecord>>,
    clock: BTreeMap<RunId, BTreeMap<ClockKey, f64>>,
    metadata: BTreeMap<RunId, BTreeMap<u64, MetadataUpdate>>,
    pools: BTreeMap<String, Vec<PoolPlace>>,
    concurrency: BTreeMap<String, Vec<ConcurrencyPlace>>,
    store: BTreeMap<String, StoreEntry>,
    store_revisions: BTreeMap<String, u64>,
    timers: BTreeMap<TimerTarget, i64>,
}

impl JournalStore for MemoryTx {
    type Error = MemoryJournalError;

    fn run(&mut self, id: &RunId) -> Result<Option<Run>, Self::Error> {
        Ok(self.runs.get(id).cloned())
    }

    fn run_by_key(&mut self, workflow: &str, key: &str) -> Result<Option<Run>, Self::Error> {
        Ok(self
            .runs
            .values()
            .find(|run| run.workflow == workflow && run.key.as_deref() == Some(key))
            .cloned())
    }

    fn list_runs(&mut self, filter: &RunsFilter) -> Result<Vec<Run>, Self::Error> {
        let cursor = match &filter.before {
            Some(before) => {
                let Some(run) = self.runs.get(before) else {
                    return Ok(Vec::new());
                };
                Some((run.effective_started_at(), run.id.clone()))
            }
            None => None,
        };
        let mut matched: Vec<Run> = self
            .runs
            .values()
            .filter(|run| {
                filter.matches(run)
                    && cursor.as_ref().is_none_or(|(cursor_ts, cursor_id)| {
                        (run.effective_started_at(), run.id.as_str())
                            < (*cursor_ts, cursor_id.as_str())
                    })
            })
            .cloned()
            .collect();
        matched.sort_by(|a, b| {
            (b.effective_started_at(), b.id.as_str())
                .cmp(&(a.effective_started_at(), a.id.as_str()))
        });
        matched.truncate(filter.effective_limit());
        Ok(matched)
    }

    fn put_run(&mut self, run: &Run) -> Result<(), Self::Error> {
        self.runs.insert(run.id.clone(), run.clone());
        Ok(())
    }

    fn remove_run(&mut self, id: &RunId) -> Result<(), Self::Error> {
        self.runs.remove(id);
        self.calls.remove(id);
        self.clock.remove(id);
        self.metadata.remove(id);
        for places in self.pools.values_mut() {
            places.retain(|place| place.run != *id);
        }
        for places in self.concurrency.values_mut() {
            places.retain(|place| place.run != *id);
        }
        self.timers.retain(|target, _| match target {
            TimerTarget::Call { run, .. } | TimerTarget::Resume { run } => run != id,
            TimerTarget::Trigger { .. } => true,
        });
        Ok(())
    }

    fn deleted_key_receipt(
        &mut self,
        workflow: &str,
        key: &str,
    ) -> Result<Option<DeletedKeyReceipt>, Self::Error> {
        Ok(self
            .deleted_keys
            .get(&(workflow.to_owned(), key.to_owned()))
            .cloned())
    }

    fn put_deleted_key_receipt(&mut self, receipt: &DeletedKeyReceipt) -> Result<(), Self::Error> {
        self.deleted_keys.insert(
            (receipt.workflow.clone(), receipt.key.clone()),
            receipt.clone(),
        );
        Ok(())
    }

    fn version(&mut self, version: &VersionHash) -> Result<Option<VersionSource>, Self::Error> {
        Ok(self.versions.get(version).cloned())
    }

    fn put_version(&mut self, source: &VersionSource) -> Result<(), Self::Error> {
        self.versions.insert(source.version.clone(), source.clone());
        Ok(())
    }

    fn calls(&mut self, run: &RunId) -> Result<Vec<CallRecord>, Self::Error> {
        let calls = self.calls.get(run);
        Ok(calls.map_or_else(Vec::new, |calls| calls.values().cloned().collect()))
    }

    fn put_call(&mut self, run: &RunId, call: &CallRecord) -> Result<(), Self::Error> {
        let calls = self.calls.entry(run.clone()).or_default();
        calls.insert(call.name.clone(), call.clone());
        Ok(())
    }

    fn clock_reads(&mut self, run: &RunId) -> Result<Vec<ClockRead>, Self::Error> {
        let reads = self.clock.get(run).into_iter().flatten();
        Ok(reads
            .map(|(key, value)| ClockRead {
                key: key.clone(),
                value: *value,
            })
            .collect())
    }

    fn put_clock_read(&mut self, run: &RunId, read: &ClockRead) -> Result<(), Self::Error> {
        let reads = self.clock.entry(run.clone()).or_default();
        reads.insert(read.key.clone(), read.value);
        Ok(())
    }

    fn remove_clock_reads(&mut self, run: &RunId, after: &str) -> Result<(), Self::Error> {
        if let Some(reads) = self.clock.get_mut(run) {
            reads.retain(|key, _| key.after.as_deref() != Some(after));
        }
        Ok(())
    }

    fn metadata_updates(&mut self, run: &RunId) -> Result<Vec<MetadataUpdate>, Self::Error> {
        let updates = self.metadata.get(run);
        Ok(updates.map_or_else(Vec::new, |entries| entries.values().cloned().collect()))
    }

    fn put_metadata_update(
        &mut self,
        run: &RunId,
        update: &MetadataUpdate,
    ) -> Result<(), Self::Error> {
        self.metadata
            .entry(run.clone())
            .or_default()
            .insert(update.sequence, update.clone());
        Ok(())
    }

    fn pool_places(&mut self, pool: &str) -> Result<Vec<PoolPlace>, Self::Error> {
        Ok(self.pools.get(pool).cloned().unwrap_or_default())
    }

    fn run_pool_places(&mut self, run: &RunId) -> Result<Vec<PoolPlace>, Self::Error> {
        Ok(self
            .pools
            .values()
            .flatten()
            .filter(|place| place.run == *run)
            .cloned()
            .collect())
    }

    fn put_pool_place(&mut self, place: &PoolPlace) -> Result<(), Self::Error> {
        let places = self.pools.entry(place.pool.clone()).or_default();
        let known = places
            .iter_mut()
            .find(|known| known.run == place.run && known.call == place.call);
        match known {
            Some(known) => *known = place.clone(),
            None => places.push(place.clone()),
        }
        Ok(())
    }

    fn remove_pool_place(
        &mut self,
        pool: &str,
        run: &RunId,
        call: &str,
    ) -> Result<(), Self::Error> {
        if let Some(places) = self.pools.get_mut(pool) {
            places.retain(|place| place.run != *run || place.call != call);
        }
        Ok(())
    }

    fn concurrency_places(&mut self, workflow: &str) -> Result<Vec<ConcurrencyPlace>, Self::Error> {
        Ok(self.concurrency.get(workflow).cloned().unwrap_or_default())
    }

    fn put_concurrency_place(&mut self, place: &ConcurrencyPlace) -> Result<(), Self::Error> {
        let places = self.concurrency.entry(place.workflow.clone()).or_default();
        let known = places.iter_mut().find(|known| known.run == place.run);
        match known {
            Some(known) => *known = place.clone(),
            None => places.push(place.clone()),
        }
        Ok(())
    }

    fn remove_concurrency_place(&mut self, workflow: &str, run: &RunId) -> Result<(), Self::Error> {
        if let Some(places) = self.concurrency.get_mut(workflow) {
            places.retain(|place| place.run != *run);
        }
        Ok(())
    }

    fn store_entry(&mut self, key: &str) -> Result<Option<StoreEntry>, Self::Error> {
        Ok(self.store.get(key).cloned())
    }

    fn store_entries(&mut self, prefix: &str) -> Result<Vec<StoreEntry>, Self::Error> {
        Ok(self
            .store
            .values()
            .filter(|entry| entry.key.starts_with(prefix))
            .cloned()
            .collect())
    }

    fn store_revision(&mut self, key: &str) -> Result<u64, Self::Error> {
        let tracked = self.store_revisions.get(key).copied().unwrap_or(0);
        let live = self.store.get(key).map_or(0, |entry| entry.revision);
        Ok(tracked.max(live))
    }

    fn put_store_entry(&mut self, entry: &StoreEntry) -> Result<(), Self::Error> {
        let rev = self.store_revisions.entry(entry.key.clone()).or_insert(0);
        *rev = (*rev).max(entry.revision);
        self.store.insert(entry.key.clone(), entry.clone());
        Ok(())
    }

    fn remove_store_entry(&mut self, key: &str) -> Result<(), Self::Error> {
        if let Some(removed) = self.store.remove(key) {
            let rev = self.store_revisions.entry(removed.key).or_insert(0);
            *rev = (*rev).max(removed.revision);
        }
        Ok(())
    }

    fn due_timers(&mut self, now: i64) -> Result<Vec<Timer>, Self::Error> {
        let mut due: Vec<Timer> = self
            .timers
            .iter()
            .filter(|(_, due_at)| **due_at <= now)
            .map(|(target, due_at)| Timer {
                target: target.clone(),
                due_at: *due_at,
            })
            .collect();
        due.sort_by_key(|timer| timer.due_at);
        Ok(due)
    }

    fn put_timer(&mut self, timer: &Timer) -> Result<(), Self::Error> {
        self.timers.insert(timer.target.clone(), timer.due_at);
        Ok(())
    }

    fn remove_timer(&mut self, target: &TimerTarget) -> Result<(), Self::Error> {
        self.timers.remove(target);
        Ok(())
    }
}
