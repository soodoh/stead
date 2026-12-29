//! The engine's host: the interface behind every effect a Run has.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use crate::journal::JournalStore;
use crate::load::LoadedFolder;
use crate::run::RunId;

/// The waits before each retry of a paused Run, unless its Workflow or the user sets others.
pub const DEFAULT_RESUME_AFTER: [Duration; 4] = [
    Duration::from_mins(5),
    Duration::from_mins(10),
    Duration::from_mins(30),
    Duration::from_mins(60),
];

/// What Steady provides to the engine: transactions on its database, the clock, randomness, and the
/// calls that reach outside a Run.
///
/// The engine runs a Run on one thread and never needs these futures to be `Send`. It drops them
/// when it drops the Run's live context, which has to cancel what they do.
#[expect(
    async_fn_in_trait,
    reason = "a Run's JS context stays on one thread, so its host's futures need no Send bound"
)]
pub trait WorkflowHost {
    /// How the database fails.
    type JournalError: Error + Send + 'static;

    /// The transaction handle, which reads and writes the journal.
    type Tx<'t>: JournalStore<Error = Self::JournalError>;

    /// Opens a transaction, hands it to `work`, and commits it if `work` succeeds. If `work` fails,
    /// it rolls everything back and returns that error. The work can run on another thread.
    async fn transact<T: Send + 'static>(
        &self,
        work: impl for<'t> FnOnce(&mut Self::Tx<'t>) -> Result<T, Self::JournalError> + Send + 'static,
    ) -> Result<T, Self::JournalError>;

    /// The time, in milliseconds since the Unix epoch.
    fn now(&self) -> i64;

    /// The Environment's local time zone, in which `daily` Triggers are evaluated.
    fn time_zone(&self) -> TimeZone {
        TimeZone::system()
    }

    /// Waits until the clock reaches `due`, in milliseconds since the Unix epoch.
    async fn sleep_until(&self, due: i64);

    /// A random number from 0 up to but not including 1.
    fn random(&self) -> f64;

    /// The newest good set of Workflows. New Runs start from it, and Runs move to it.
    fn workflows(&self) -> Arc<LoadedFolder>;

    /// The waits before each retry of a paused Run whose Workflow sets no `resumeAfter`.
    fn resume_after(&self) -> Vec<Duration> {
        DEFAULT_RESUME_AFTER.to_vec()
    }

    /// Makes an id for a Run that a workflow starts.
    fn new_run_id(&self) -> RunId;

    /// Hears that a Run is ready to drive — because it was started, resumed, cancelled, or freed
    /// from a Pool or `concurrency` wait. The change is committed by then. Call
    /// [`Engine::drive`](crate::Engine::drive) for each of these, on the engine that drives the Run
    /// already if there is one.
    fn wake(&self, run: &RunId);

    /// Stops the agents that a cancelled Run has at work. Nothing the Run does starts one until
    /// this returns. A crash can have it called again.
    async fn stop_agents(&self, run: &RunId) -> Result<(), HostError>;

    /// Runs a program to its end. A non-zero exit is a result, not an error.
    async fn exec(&self, request: ExecRequest) -> Result<ExecOutput, HostError>;
}

/// A program for [`WorkflowHost::exec`] to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecRequest {
    /// The program's name or path.
    pub cmd: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// The directory to run it in, if the workflow named one.
    pub cwd: Option<String>,
    /// Variables to add to Steady's environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// What it reads from standard input.
    pub input: Option<String>,
}

/// How a program ended, and what it wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecOutput {
    /// Its exit code, unless a signal ended it.
    pub code: Option<i32>,
    /// What it wrote to standard output.
    pub stdout: String,
    /// What it wrote to standard error.
    pub stderr: String,
    /// The signal that ended it, such as `"SIGTERM"`.
    pub signal: Option<String>,
}

/// Why a host call failed. The workflow gets it as a thrown `Error` with this message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostError {
    /// The `Error`'s message.
    pub message: String,
}

impl HostError {
    /// Creates an error with this message.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for HostError {}
