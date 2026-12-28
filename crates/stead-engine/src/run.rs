//! Runs and their states.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::journal::present;
use crate::js::JsError;
use crate::version::VersionHash;

/// A Run's id, which the caller that starts it chooses.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(String);

impl RunId {
    /// Wraps an id. It has to be unique among all Runs.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The id as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a Run is in its life. A Run never fails for good: an error pauses it, and once its retries
/// run out it is held for the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// Its code runs, or is about to.
    Running,
    /// It waits on an ask, a sleep, a Pool, a PR, an agent, or its Workflow's `concurrency`.
    Waiting,
    /// An uncaught error stopped it until its next retry.
    Paused,
    /// Its retries ran out, and it waits in Needs you.
    Held,
    /// Workflows are turned off.
    Suspended,
    /// Its body returned.
    Completed,
    /// It ended itself with `stop`.
    Stopped,
    /// It ended itself with `skip`.
    Skipped,
    /// Someone cancelled it.
    Cancelled,
}

impl RunState {
    /// Whether the Run is over. A finished Run never runs again and never changes state.
    pub fn is_finished(self) -> bool {
        match self {
            Self::Running | Self::Waiting | Self::Paused | Self::Held | Self::Suspended => false,
            Self::Completed | Self::Stopped | Self::Skipped | Self::Cancelled => true,
        }
    }
}

/// How a Run's body ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    /// It returned.
    Completed,
    /// It called `stop`.
    Stopped,
    /// It called `skip`.
    Skipped,
    /// Someone cancelled the Run.
    Cancelled,
}

impl From<RunOutcome> for RunState {
    fn from(outcome: RunOutcome) -> Self {
        match outcome {
            RunOutcome::Completed => Self::Completed,
            RunOutcome::Stopped => Self::Stopped,
            RunOutcome::Skipped => Self::Skipped,
            RunOutcome::Cancelled => Self::Cancelled,
        }
    }
}

/// The end of a Run's body, which `onEnd` is told.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEnd {
    /// How it ended.
    pub outcome: RunOutcome,
    /// Why, unless it returned.
    pub reason: Option<String>,
}

/// What a Run is about: an issue or pull request URL, or a Thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RunSubject {
    /// An issue or pull request URL.
    Url(String),
    /// A Thread, matching `ThreadRef` (`{ threadId }`) in `@stead/workflow`.
    Thread {
        /// The Thread's id.
        #[serde(rename = "threadId")]
        thread_id: String,
    },
}

/// One execution of a Workflow, as the journal stores it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    /// Its id.
    pub id: RunId,
    /// The name of its Workflow.
    pub workflow: String,
    /// Its key, which is unique among the Workflow's Runs.
    pub key: Option<String>,
    /// The version of the Workflow's source it runs.
    pub version: VersionHash,
    /// The version it moves to at its next durable call.
    pub upgrade_to: Option<VersionHash>,
    /// What it was started with.
    pub payload: Value,
    /// The title it gave itself.
    pub title: Option<String>,
    /// The tags it gave itself.
    pub tags: Vec<String>,
    /// The URL or Thread it is about.
    pub subject: Option<RunSubject>,
    /// Its state.
    pub state: RunState,
    /// How its body ended. The body never runs again after that: `onEnd` runs, and then the state
    /// follows.
    pub end: Option<RunEnd>,
    /// Whether its agents have to be stopped before `onEnd` runs, because it was cancelled.
    pub stop_agents: bool,
    /// What the body returned, once that has ended. `None` is JavaScript's `undefined`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub result: Option<Value>,
    /// The uncaught error that paused it, until it runs again.
    pub error: Option<JsError>,
    /// How many entries of `resumeAfter` it has used up since it last got any further.
    pub resumes: u32,
    /// When it was created, in milliseconds since the Unix epoch.
    pub created_at: i64,
    /// When its code first ran.
    pub started_at: Option<i64>,
    /// When it finished.
    pub finished_at: Option<i64>,
}

/// What [`Engine::start`](crate::Engine::start) makes a Run from.
#[derive(Debug, Clone, PartialEq)]
pub struct NewRun {
    /// The Run's id.
    pub id: RunId,
    /// The name of the Workflow to run.
    pub workflow: String,
    /// A key that names this Run among the Workflow's Runs.
    pub key: Option<String>,
    /// The value the body is called with.
    pub payload: Value,
}
