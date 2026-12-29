//! The journal: what the engine records about Runs, and the storage it needs for that.
//!
//! The engine doesn't own a database (ADR 0014). [`JournalStore`] is implemented by the transaction
//! handle that [`WorkflowHost::transact`](crate::WorkflowHost::transact) passes in, so every write
//! commits together with the other changes in that transaction.

use std::collections::BTreeMap;
use std::error::Error;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::console::ConsoleLog;
use crate::js::JsError;
use crate::run::{Run, RunId, RunSubject, RunsFilter};
use crate::version::VersionHash;

/// The engine's storage, within one transaction. Reads see the transaction's own writes.
///
/// A `put_` method replaces what has the same identity.
pub trait JournalStore {
    /// How the database fails.
    type Error: Error + Send + 'static;

    /// Reads a Run.
    fn run(&mut self, id: &RunId) -> Result<Option<Run>, Self::Error>;
    /// Finds the Run of a Workflow that has this key, whatever its state and version.
    fn run_by_key(&mut self, workflow: &str, key: &str) -> Result<Option<Run>, Self::Error>;
    /// Lists Runs matching `filter`, ordered newest first by
    /// [`Run::effective_started_at`] descending, then [`Run::id`] descending.
    ///
    /// `filter.key_prefix` must be treated as a literal prefix (never a wildcard pattern) and
    /// excludes Runs with no key. `filter.limit` is clamped to `1..=500` (default `500`).
    /// `filter.before` names a cursor Run id and returns only Runs strictly after it in the sort
    /// order (or empty if no Run has that id). `RunState::Skipped` Runs are included.
    fn list_runs(&mut self, filter: &RunsFilter) -> Result<Vec<Run>, Self::Error>;
    /// Writes a Run, by its id.
    fn put_run(&mut self, run: &Run) -> Result<(), Self::Error>;
    /// Deletes a finished Run and its per-Run journal records (calls, clock reads, metadata).
    /// Callers deleting a keyed Run must also write a [`DeletedKeyReceipt`] in the same
    /// transaction so its key can never be reused.
    fn remove_run(&mut self, id: &RunId) -> Result<(), Self::Error>;
    /// Reads the receipt left behind when a Run of `workflow` with `key` was deleted.
    fn deleted_key_receipt(
        &mut self,
        workflow: &str,
        key: &str,
    ) -> Result<Option<DeletedKeyReceipt>, Self::Error>;
    /// Records a receipt for a deleted Run's `(workflow, key)` pair.
    fn put_deleted_key_receipt(&mut self, receipt: &DeletedKeyReceipt) -> Result<(), Self::Error>;

    /// Reads a version's source.
    fn version(&mut self, version: &VersionHash) -> Result<Option<VersionSource>, Self::Error>;
    /// Keeps a version's source, by its hash.
    fn put_version(&mut self, source: &VersionSource) -> Result<(), Self::Error>;

    /// Reads every durable call of a Run, in any order.
    fn calls(&mut self, run: &RunId) -> Result<Vec<CallRecord>, Self::Error>;
    /// Writes a durable call, by its Run and name.
    fn put_call(&mut self, run: &RunId, call: &CallRecord) -> Result<(), Self::Error>;

    /// Reads every journaled clock and random value of a Run, in any order.
    fn clock_reads(&mut self, run: &RunId) -> Result<Vec<ClockRead>, Self::Error>;
    /// Writes a clock or random value, by its Run and [`ClockRead::key`].
    fn put_clock_read(&mut self, run: &RunId, read: &ClockRead) -> Result<(), Self::Error>;
    /// Deletes a Run's values whose [`ClockKey::after`] is this call.
    fn remove_clock_reads(&mut self, run: &RunId, after: &str) -> Result<(), Self::Error>;

    /// Reads every metadata update of a Run, in the order they were recorded.
    fn metadata_updates(&mut self, run: &RunId) -> Result<Vec<MetadataUpdate>, Self::Error>;
    /// Records a metadata update of a Run, by its Run and [`MetadataUpdate::sequence`].
    fn put_metadata_update(
        &mut self,
        run: &RunId,
        update: &MetadataUpdate,
    ) -> Result<(), Self::Error>;

    /// Reads the places in a Pool, held and waited for, in the order they were first written.
    fn pool_places(&mut self, pool: &str) -> Result<Vec<PoolPlace>, Self::Error>;
    /// Reads every place a Run holds or waits for, across all Pools.
    fn run_pool_places(&mut self, run: &RunId) -> Result<Vec<PoolPlace>, Self::Error>;
    /// Writes a place, by its Pool, Run and call. A new one goes to the end of the queue, and a
    /// known one keeps its position.
    fn put_pool_place(&mut self, place: &PoolPlace) -> Result<(), Self::Error>;
    /// Gives a place back, if there is one.
    fn remove_pool_place(&mut self, pool: &str, run: &RunId, call: &str)
    -> Result<(), Self::Error>;

    /// Reads the places for a Workflow's `concurrency` cap, held and waited for, in the order they
    /// were first written.
    fn concurrency_places(&mut self, workflow: &str) -> Result<Vec<ConcurrencyPlace>, Self::Error>;
    /// Writes a concurrency place, by its Workflow and Run. A new one goes to the end of the queue,
    /// and a known one keeps its position.
    fn put_concurrency_place(&mut self, place: &ConcurrencyPlace) -> Result<(), Self::Error>;
    /// Gives a concurrency place back, if there is one.
    fn remove_concurrency_place(&mut self, workflow: &str, run: &RunId) -> Result<(), Self::Error>;

    /// Reads a Store entry.
    fn store_entry(&mut self, key: &str) -> Result<Option<StoreEntry>, Self::Error>;
    /// Reads the Store entries whose key starts with exactly `prefix`, by key.
    fn store_entries(&mut self, prefix: &str) -> Result<Vec<StoreEntry>, Self::Error>;
    /// Reads the highest revision ever written for a Store key (including deleted entries), or `0`
    /// if the key has never been written.
    fn store_revision(&mut self, key: &str) -> Result<u64, Self::Error>;
    /// Writes a Store entry, by its key.
    fn put_store_entry(&mut self, entry: &StoreEntry) -> Result<(), Self::Error>;
    /// Deletes a Store entry, if there is one, while preserving [`Self::store_revision`] so a
    /// subsequent write still receives a strictly higher revision.
    fn remove_store_entry(&mut self, key: &str) -> Result<(), Self::Error>;

    /// Reads the timers due at or before `now`, the earliest first.
    fn due_timers(&mut self, now: i64) -> Result<Vec<Timer>, Self::Error>;
    /// Sets a timer, by its target.
    fn put_timer(&mut self, timer: &Timer) -> Result<(), Self::Error>;
    /// Clears a timer, if there is one.
    fn remove_timer(&mut self, target: &TimerTarget) -> Result<(), Self::Error>;
}

/// A receipt left behind when a keyed Run is deleted, so its `(workflow, key)` cannot be
/// started again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedKeyReceipt {
    /// The Workflow's name.
    pub workflow: String,
    /// The deleted Run's key.
    pub key: String,
    /// The deleted Run's id.
    pub run_id: RunId,
    /// When the Run was deleted, in milliseconds since the Unix epoch.
    pub deleted_at: i64,
}

/// The source closure of one version of an entry point, which outlives changes to the files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionSource {
    /// The hash over the rest.
    pub version: VersionHash,
    /// The entry point's path in the workflows folder.
    pub entry_path: String,
    /// The TypeScript source of the entry point and of every file it imports, by path.
    pub sources: BTreeMap<String, String>,
}

/// One durable call of a Run, which its name identifies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallRecord {
    /// Its name, unique in the Run.
    pub name: String,
    /// What kind of call it is.
    pub kind: CallKind,
    /// Whether `onEnd` made it. Otherwise the body did.
    pub on_end: bool,
    /// When it last started, in milliseconds since the Unix epoch.
    pub started_at: i64,
    /// When a durable timer call is due, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<i64>,
    /// Its place in the Run's event order when a `within` Pool place was acquired, so replay
    /// starts its body at the exact point it entered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entered_order: Option<u64>,
    /// The failed attempts that others followed, or will follow, because of its `retry`. The failure
    /// of the last one is in `settled`.
    pub retrying: Option<Retrying>,
    /// How it ended. `None` while it runs or waits to try again, and after a crash or restart cut
    /// it off.
    pub settled: Option<Settled>,
    /// What it wrote to `console`.
    pub console: ConsoleLog,
}

/// The kinds of durable call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallKind {
    /// `step(name, …)`
    Step,
    /// `step.try(name, …)`, which hands the workflow its failure as a value. That is a result like
    /// any other, so a pause never has it run again.
    StepTry,
    /// `sleep(name, duration)`, a durable timer.
    Sleep,
    /// `within(pool, { limit }, fn)`, a named Pool place held across its body.
    Pool,
}

/// The failed attempts of a Step that tries again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retrying {
    /// How many of them there are.
    pub failed: u32,
    /// The last one's error.
    pub error: JsError,
    /// When the attempt after that starts or started, at the earliest, in milliseconds since the Unix epoch.
    pub next_at: i64,
}

/// The end of a durable call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settled {
    /// Its place in the order the Run's calls ended. Replay hands results back in this order, so
    /// calls that ran at the same time finish as they did before.
    pub order: u64,
    /// When it ended, in milliseconds since the Unix epoch.
    pub at: i64,
    /// What came of it.
    pub outcome: CallOutcome,
}

/// What came of a durable call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CallOutcome {
    /// It returned.
    Done {
        /// The value's JSON form. `None` is JavaScript's `undefined`, and `null` is `Some`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present"
        )]
        value: Option<Value>,
    },
    /// It threw.
    Failed {
        /// The error, which replay throws again.
        error: JsError,
        /// The failed calls whose errors it was made from. A retry runs them again, too.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        calls: Vec<String>,
        /// Whether the next replay runs the call again. A pause marks the failures that caused it,
        /// and those that may have, which can include ones the workflow handled.
        retry: bool,
    },
}

/// Reads a field that is there, so that a JSON `null` stays a value.
pub(crate) fn present<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(de).map(Some)
}

/// What a workflow read outside a Step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockSource {
    /// `Date.now()` or `new Date()`
    Now,
    /// `Math.random()`
    Random,
}

/// The identity of a [`ClockRead`] in its Run.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ClockKey {
    /// What was read.
    pub source: ClockSource,
    /// Whether `onEnd` read it. Otherwise the body did.
    pub on_end: bool,
    /// The name of the durable call that ended before the read, if one had.
    pub after: Option<String>,
    /// How many reads of the same source came before it after that call.
    pub ordinal: u32,
}

/// A journaled value of `Date.now()` or `Math.random()`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClockRead {
    /// Which read it was.
    pub key: ClockKey,
    /// The value it returned.
    pub value: f64,
}

/// One change a Run made to its title, tags or subject, as recorded in the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataUpdate {
    /// Its order among the Run's metadata updates, starting at 0.
    pub sequence: u64,
    /// When it took effect, in milliseconds since the Unix epoch.
    pub at: i64,
    /// Whether `onEnd` made it. Otherwise the body did.
    pub on_end: bool,
    /// The Step that made it, if it came from inside a Step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// The durable call that ended before it, when made outside a Step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// How many updates of the same field came before it after that call, outside a Step.
    pub ordinal: u32,
    /// The field and its new value.
    pub change: MetadataChange,
}

/// Which metadata field a [`MetadataUpdate`] changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MetadataField {
    Title,
    Tags,
    Subject,
}

/// What a [`MetadataUpdate`] changed on its Run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "field", content = "value", rename_all = "snake_case")]
pub enum MetadataChange {
    /// `title(text)`
    Title(String),
    /// `tags(list)`
    Tags(Vec<String>),
    /// `subject(target)`
    Subject(RunSubject),
}

impl MetadataChange {
    pub(crate) fn field(&self) -> MetadataField {
        match self {
            Self::Title(_) => MetadataField::Title,
            Self::Tags(_) => MetadataField::Tags,
            Self::Subject(_) => MetadataField::Subject,
        }
    }

    pub(crate) fn apply_to(&self, run: &mut Run) {
        match self {
            Self::Title(text) => run.title = Some(text.clone()),
            Self::Tags(list) => run.tags = list.clone(),
            Self::Subject(target) => run.subject = Some(target.clone()),
        }
    }
}

/// A Run's place in a Pool, either held or in the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoolPlace {
    /// The Pool's name.
    pub pool: String,
    /// The Run.
    pub run: RunId,
    /// The name of the durable call that asked for the place.
    pub call: String,
    /// Whether the Run holds the place. Otherwise it waits for it.
    pub held: bool,
}

/// A Run's place in its Workflow's `concurrency` cap, either held or in the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcurrencyPlace {
    /// The Workflow's name.
    pub workflow: String,
    /// The Run.
    pub run: RunId,
    /// Whether the Run holds a slot. Otherwise it waits for one.
    pub held: bool,
}

/// An entry of the Store.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreEntry {
    /// Its key.
    pub key: String,
    /// Its value.
    pub value: Value,
    /// Its revision, which every write raises.
    pub revision: u64,
    /// The Run that last wrote it. `None` when the last write came from outside a Run.
    pub writer: Option<RunId>,
    /// When it was last written, in milliseconds since the Unix epoch.
    pub updated_at: i64,
}

/// A durable timer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timer {
    /// What it wakes, which also identifies it.
    pub target: TimerTarget,
    /// When it is due, in milliseconds since the Unix epoch.
    pub due_at: i64,
}

/// What a [`Timer`] wakes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimerTarget {
    /// A durable call that waits, such as a sleep.
    Call {
        /// The Run.
        run: RunId,
        /// The call's name.
        call: String,
    },
    /// The retry of a paused Run, which [`Engine::drive`](crate::Engine::drive) starts.
    Resume {
        /// The Run.
        run: RunId,
    },
    /// A Workflow's Trigger.
    Trigger {
        /// The Workflow's name.
        workflow: String,
        /// The Trigger's canonical rule key (e.g. `every:60000` or `daily:09:00:mon,fri`).
        trigger: String,
    },
}
