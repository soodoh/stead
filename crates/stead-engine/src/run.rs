//! Runs and their states.

use std::cmp::Ordering;
use std::fmt;

use jiff::Timestamp;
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

impl Run {
    /// Effective start timestamp in ms since Unix epoch (`started_at` once code ran, else
    /// `created_at`), used for `runs()` newest-first ordering and `RunSummary.startedAt`.
    pub fn effective_started_at(&self) -> i64 {
        self.started_at.unwrap_or(self.created_at)
    }

    /// Sort key for newest-first `runs()` ordering: `(effective_started_at, id)`.
    pub(crate) fn order_key(&self) -> (i64, &str) {
        (self.effective_started_at(), self.id.as_str())
    }

    /// Whether this Run appears strictly after `cursor` in newest-first order.
    pub(crate) fn is_after_cursor(&self, cursor: &(i64, RunId)) -> bool {
        self.order_key() < (cursor.0, cursor.1.as_str())
    }
}

/// Orders Runs newest first by [`Run::effective_started_at`] descending, then [`Run::id`]
/// descending.
pub(crate) fn cmp_runs_newest_first(a: &Run, b: &Run) -> Ordering {
    b.order_key().cmp(&a.order_key())
}

/// Default number of Runs returned by [`Engine::runs`](crate::Engine::runs) and JS `runs()`.
pub const DEFAULT_RUNS_LIMIT: u32 = 500;

/// Maximum number of Runs returned by [`Engine::runs`](crate::Engine::runs) and JS `runs()`.
pub const MAX_RUNS_LIMIT: u32 = 500;

/// Filters and pagination for listing Runs, matching `RunsFilter` in `@stead/workflow`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunsFilter {
    /// Restrict to Runs of this Workflow name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    /// Restrict to Runs in this state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<RunState>,
    /// Literal prefix of the Run's key (not a pattern; excludes Runs without a key).
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "keyPrefix")]
    pub key_prefix: Option<String>,
    /// Restrict to Runs carrying this tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Restrict to Runs with this exact subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<RunSubject>,
    /// Page size; clamped to `1..=500`, defaulting to `500`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Cursor Run id; returns the page strictly after this Run in newest-first order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<RunId>,
}

impl RunsFilter {
    /// Returns the effective page size clamped to `1..=500` (default `500`).
    pub fn effective_limit(&self) -> usize {
        self.limit
            .map_or(DEFAULT_RUNS_LIMIT, |n| n.clamp(1, MAX_RUNS_LIMIT)) as usize
    }

    /// Whether `run` matches all filter predicates (ignoring `limit` and `before`).
    pub(crate) fn matches(&self, run: &Run) -> bool {
        if let Some(workflow) = &self.workflow
            && run.workflow != *workflow
        {
            return false;
        }
        if let Some(status) = self.status
            && run.state != status
        {
            return false;
        }
        if let Some(prefix) = &self.key_prefix
            && !run
                .key
                .as_deref()
                .is_some_and(|key| key.starts_with(prefix.as_str()))
        {
            return false;
        }
        if let Some(tag) = &self.tag
            && !run.tags.iter().any(|candidate| candidate == tag)
        {
            return false;
        }
        if let Some(subject) = &self.subject
            && run.subject.as_ref() != Some(subject)
        {
            return false;
        }
        true
    }
}

/// A compact summary of a Run, matching `RunSummary` in `@stead/workflow`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunSummary {
    /// The Run's id.
    pub id: RunId,
    /// The name of its Workflow.
    pub workflow: String,
    /// Its deduplication key, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The title it gave itself, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Its current state.
    pub status: RunState,
    /// The reason or error behind the status, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The tags it gave itself.
    pub tags: Vec<String>,
    /// What it is about, if set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<RunSubject>,
    /// Effective start time (RFC 3339 UTC string).
    pub started_at: String,
    /// Finish time (RFC 3339 UTC string), if the Run has finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
}

impl RunSummary {
    /// Builds a [`RunSummary`] from a journal [`Run`].
    pub fn from_run(run: &Run) -> Self {
        let detail = match run.state {
            RunState::Paused | RunState::Held => run.error.as_ref().and_then(error_detail),
            _ => run
                .end
                .as_ref()
                .and_then(|end| end.reason.clone())
                .or_else(|| run.error.as_ref().and_then(error_detail)),
        };
        Self {
            id: run.id.clone(),
            workflow: run.workflow.clone(),
            key: run.key.clone(),
            title: run.title.clone(),
            status: run.state,
            detail,
            tags: run.tags.clone(),
            subject: run.subject.clone(),
            started_at: format_timestamp_ms(run.effective_started_at()),
            ended_at: run.finished_at.map(format_timestamp_ms),
        }
    }
}

fn error_detail(err: &JsError) -> Option<String> {
    if !err.message.is_empty() {
        Some(err.message.clone())
    } else {
        err.name.clone()
    }
}

fn format_timestamp_ms(millis: i64) -> String {
    Timestamp::from_millisecond(millis)
        .map(|ts| ts.to_string())
        .unwrap_or_else(|_| millis.to_string())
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
    /// What the Run is about, if known at start time.
    pub subject: Option<RunSubject>,
}
