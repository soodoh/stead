//! Live git status for a Project's repository or a Thread's workspace, published to the
//! Environment index under [`GIT_STATUS_RECORD_KIND`].

use serde::{Deserialize, Serialize};

/// The [kind](crate::environment_index::IndexRecord::kind) of a git status record in the
/// Environment index. Its [key](crate::environment_index::IndexRecord::key) is a Project's
/// [`ProjectId`](crate::project::ProjectId) or a Thread's
/// [`ThreadId`](crate::thread_log::ThreadId), and its value has the shape of
/// [`GitStatusRecord`].
pub const GIT_STATUS_RECORD_KIND: &str = "git_status";

/// Where a pull request stands, for the badge on a [`GitStatusRecord`].
///
/// Later work may add states, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PullRequestState {
    /// Open and ready for review.
    Open,
    /// Open draft pull request.
    Draft,
    /// Merged into its base branch.
    Merged,
    /// Closed without merging.
    Closed,
}

/// The pull request badge slot on a [`GitStatusRecord`], populated by the forge.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct PullRequestBadge {
    /// The pull request number.
    pub number: u64,
    /// The pull request's state.
    pub state: PullRequestState,
}

/// Live git status for a Project's repository or a Thread's workspace, published to the
/// Environment index under [`GIT_STATUS_RECORD_KIND`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct GitStatusRecord {
    /// Current branch name, or `None` when `HEAD` is detached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Number of dirty working tree entries (staged, unstaged, conflicted, or untracked).
    #[serde(default)]
    pub dirty_count: u64,
    /// Commits on `HEAD` ahead of its upstream tracking branch, or `None` without an upstream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ahead: Option<u64>,
    /// Commits on the upstream tracking branch ahead of `HEAD`, or `None` without an upstream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behind: Option<u64>,
    /// Optional pull request badge populated by the forge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pull_request: Option<PullRequestBadge>,
}
