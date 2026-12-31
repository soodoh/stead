//! Steady's workflow engine (ADR 0010). It shares Steady's database transactions but doesn't own
//! the database, and depends on no other workspace crate (ADR 0014).
//!
//! [`load_folder`] turns a workflows folder into Workflow definitions. An [`Engine`] runs them on a
//! [`WorkflowHost`], which Steady implements and [`MemoryHost`] stands in for in tests.
#![deny(missing_docs)]

mod awaits;
mod console;
mod controls;
mod definition;
mod duration;
mod engine;
mod host;
mod journal;
mod js;
mod live;
mod load;
mod memory;
mod modules;
mod queues;
mod run;
mod schema;
mod strip;
mod triggers;
mod version;
mod writes;

pub use console::{ConsoleLevel, ConsoleLine, ConsoleLog, STEP_CONSOLE_CAP};
pub use definition::{DefinitionError, TriggerSpec, WorkflowDefinition};
pub use engine::{Engine, RunError};
pub use host::{DEFAULT_RESUME_AFTER, ExecOutput, ExecRequest, HostError, WorkflowHost};
pub use jiff::tz::TimeZone;
pub use journal::{
    CallKind, CallOutcome, CallRecord, ClockKey, ClockRead, ClockSource, ConcurrencyPlace,
    DeletedKeyReceipt, JournalStore, MetadataChange, MetadataUpdate, PoolPlace, Retrying, Settled,
    StoreEntry, Timer, TimerTarget, VersionSource,
};
pub use js::{JsError, JsErrorKind};
pub use load::{
    LoadError, LoadedEntry, LoadedFolder, RegisteredWorkflow, entry_points, load_folder,
};
pub use memory::{MemoryHost, MemoryJournalError, MemoryTx};
pub use modules::ModuleError;
pub use run::{
    DEFAULT_RUNS_LIMIT, MAX_RUNS_LIMIT, NewRun, Run, RunEnd, RunId, RunOutcome, RunState,
    RunSubject, RunSummary, RunsFilter,
};
pub use schema::{Mismatch, SchemaError, validate};
pub use strip::{StackFrame, StripError};
pub use triggers::{
    DAILY_LATE_GRACE, ParsedTrigger, TriggerError, TriggerFire, TriggerMode, TriggerPlan, Weekday,
    format_due_time, next_due_after, plan_trigger,
};
pub use version::VersionHash;
