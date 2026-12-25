//! Workflow definition metadata extracted from loaded TypeScript modules.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A declarative Trigger registered on a Workflow definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TriggerSpec {
    /// Fires repeatedly at a duration interval (e.g. `every("1 minute")`).
    Every {
        /// Interval duration string passed to `every(...)`.
        interval: String,
    },
    /// Fires once per day at a local `"HH:MM"` time, optionally restricted to specific weekdays.
    Daily {
        /// Local time string passed to `daily(...)`.
        time: String,
        /// Optional weekday filter passed via `daily(time, { weekdays })`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        weekdays: Option<Vec<String>>,
    },
}

/// Parsed metadata for a single `workflow(name, options, body)` definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowDefinition {
    /// Unique Workflow name across the workflows folder.
    pub name: String,
    /// Optional JSON Schema for the Workflow payload.
    pub payload: Option<Value>,
    /// Optional JSON Schema for the Workflow return value.
    pub returns: Option<Value>,
    /// Triggers declared on this Workflow.
    pub triggers: Vec<TriggerSpec>,
    /// Optional retry schedule durations; `None` uses the daemon default, `Some([])` holds on first error.
    pub resume_after: Option<Vec<String>>,
    /// Ask kind-to-label map declared on this Workflow.
    pub asks: BTreeMap<String, String>,
    /// Optional positive cap on concurrent Runs of this Workflow.
    pub concurrency: Option<u32>,
    /// Whether an `onEnd` handler function was supplied.
    pub has_on_end: bool,
}

/// Failure while validating an entry point's `export default` Workflow definition(s).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefinitionError {
    /// The entry point did not define a `default` export.
    MissingDefaultExport {
        /// Canonical relative path of the entry point.
        entry: String,
    },
    /// The entry point's `default` export was not a Workflow definition or array of definitions.
    InvalidDefaultExport {
        /// Canonical relative path of the entry point.
        entry: String,
        /// Human-readable reason.
        reason: String,
    },
    /// A Workflow definition had invalid options or structure.
    InvalidDefinition {
        /// Canonical relative path of the entry point.
        entry: String,
        /// Human-readable reason.
        reason: String,
    },
}

impl fmt::Display for DefinitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingDefaultExport { entry } => {
                write!(
                    f,
                    "entry point '{entry}' must export a workflow definition or array of definitions as `export default`"
                )
            }
            Self::InvalidDefaultExport { entry, reason } => {
                write!(f, "invalid `export default` in '{entry}': {reason}")
            }
            Self::InvalidDefinition { entry, reason } => {
                write!(f, "invalid workflow definition in '{entry}': {reason}")
            }
        }
    }
}

impl std::error::Error for DefinitionError {}
