//! Steady's workflow engine (ADR 0010). It shares Steady's database transactions but doesn't own
//! the database, and depends on no other workspace crate (ADR 0014).
#![deny(missing_docs)]

mod definition;
mod js;
mod load;
mod modules;
mod schema;
mod strip;
mod version;

pub use definition::{DefinitionError, TriggerSpec, WorkflowDefinition};
pub use js::JsError;
pub use load::{LoadError, LoadedEntry, LoadedFolder, RegisteredWorkflow, load_folder};
pub use modules::ModuleError;
pub use schema::{Mismatch, SchemaError, validate};
pub use strip::{StackFrame, StripError};
pub use version::VersionHash;
