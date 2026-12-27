//! What a Thread is linked to on a forge, such as GitHub: its pull requests and issues, published
//! to the Environment index under [`THREAD_LINKS_RECORD_KIND`].

use serde::{Deserialize, Serialize};

use crate::git_status::PullRequestState;

/// The [kind](crate::environment_index::IndexRecord::kind) of the record of a Thread's links in
/// the Environment index. Its [key](crate::environment_index::IndexRecord::key) is the Thread's
/// [`ThreadId`](crate::thread_log::ThreadId), and its value has the shape of
/// [`ThreadLinksRecord`]. A Thread without links has none.
pub const THREAD_LINKS_RECORD_KIND: &str = "thread_links";

/// The pull requests and issues that a Thread is linked to, in the Environment index under
/// [`THREAD_LINKS_RECORD_KIND`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ThreadLinksRecord {
    /// Its pull requests, in the order they were linked in.
    #[serde(default)]
    pub pull_requests: Vec<PullRequestCard>,
    /// Its issues, in the order they were linked in.
    #[serde(default)]
    pub issues: Vec<IssueCard>,
}

/// A pull request that a Thread is linked to, for its PR card.
///
/// What only the forge can say is left out until Steady has asked it, which it can't without a
/// login.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct PullRequestCard {
    /// Its page on the forge.
    pub url: String,
    /// Its repository, as `owner/name`.
    pub repository: String,
    /// Its number in the repository.
    pub number: u64,
    /// Whether the Thread owns it, and so is archived once it merges or closes. Any other is only
    /// context.
    pub owned: bool,
    /// Its title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Where it stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<PullRequestState>,
    /// The names of its checks that failed, while it is open.
    #[serde(default)]
    pub failing_checks: Vec<String>,
    /// What its reviews come to, while it is open. It is left out where no review is asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_decision: Option<ReviewDecision>,
    /// Whether it can be merged, while it is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mergeability: Option<Mergeability>,
}

/// What a pull request's reviews come to.
///
/// Later work may add more, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ReviewDecision {
    /// It is approved.
    Approved,
    /// A reviewer asked for changes.
    ChangesRequested,
    /// It still needs a review.
    ReviewRequired,
}

/// Whether a pull request can be merged into its base.
///
/// Later work may add more, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Mergeability {
    /// It merges cleanly.
    Mergeable,
    /// It conflicts with its base.
    Conflicting,
    /// The forge is still finding out.
    Unknown,
}

/// An issue that a Thread is linked to.
///
/// What only the forge can say is left out until Steady has asked it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct IssueCard {
    /// Its page on the forge.
    pub url: String,
    /// Its repository, as `owner/name`.
    pub repository: String,
    /// Its number in the repository.
    pub number: u64,
    /// Its title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Where it stands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<IssueState>,
}

/// Where an issue stands.
///
/// Later work may add states, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum IssueState {
    /// It is open.
    Open,
    /// It is closed.
    Closed,
}
