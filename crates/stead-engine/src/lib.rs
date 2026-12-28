//! Steady's workflow engine (ADR 0010). It shares Steady's database transactions but doesn't own
//! the database, and depends on no other workspace crate (ADR 0014).
//!
//! [`load_folder`] turns a workflows folder into Workflow definitions. An [`Engine`] runs them on a
//! [`WorkflowHost`], which Steady implements and [`MemoryHost`] stands in for in tests.
#![deny(missing_docs)]

mod awaits;
mod console;
mod definition;
mod engine;
mod host;
mod journal;
mod js;
mod load;
mod memory;
mod modules;
mod run;
mod schema;
mod strip;
mod version;

pub use console::{ConsoleLevel, ConsoleLine, ConsoleLog, STEP_CONSOLE_CAP};
pub use definition::{DefinitionError, TriggerSpec, WorkflowDefinition};
pub use engine::{Engine, RunError};
pub use host::{ExecOutput, ExecRequest, HostError, WorkflowHost};
pub use journal::{
    CallKind, CallOutcome, CallRecord, ClockKey, ClockRead, ClockSource, JournalStore, PoolPlace,
    Settled, StoreEntry, Timer, TimerTarget, VersionSource,
};
pub use js::JsError;
pub use load::{LoadError, LoadedEntry, LoadedFolder, RegisteredWorkflow, load_folder};
pub use memory::{MemoryHost, MemoryJournalError, MemoryTx};
pub use modules::ModuleError;
pub use run::{NewRun, Run, RunId, RunState};
pub use schema::{Mismatch, SchemaError, validate};
pub use strip::{StackFrame, StripError};
pub use version::VersionHash;
