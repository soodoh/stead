//! The forge: where the pull requests and issues that Threads are linked to are. GitHub is the only
//! one so far.
//!
//! - [`Forge`] is what Steady asks of one, and [`github`] asks it of GitHub;
//! - [`links`] keeps what each Thread is linked to, which pull requests it owns, and what the forge
//!   last said about them;
//! - the [`monitor`] finds the pull requests of the Threads' branches, and keeps every link up to
//!   date.

use std::fmt;

use serde::{Deserialize, Serialize};
use stead_protocol::Timestamp;
use stead_protocol::forge::{IssueState, Mergeability, ReviewDecision};
use stead_protocol::git_status::PullRequestState;
use stead_protocol::request::{ErrorCode, Outcome, ResponseBody};
use stead_protocol::thread_log::ThreadId;

use crate::database::links::{self, LinkedBy};
use crate::database::{WriteTx, threads as db_threads};
use crate::threads::refuse;

pub mod github;
pub mod monitor;

/// The host of every repository on GitHub.
const GITHUB: &str = "github.com";

/// A repository on GitHub. Its name is in lowercase, because GitHub's names ignore case.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Repository {
    owner: String,
    name: String,
}

impl Repository {
    /// The repository at a [normalised](crate::projects::git::normalize_remote_url) remote URL, if
    /// it is one on GitHub.
    pub fn from_remote(url: &str) -> Option<Self> {
        Self::parse(url.strip_prefix(GITHUB)?.strip_prefix('/')?)
    }

    /// The repository that is `owner/name`.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (owner, name) = text.split_once('/')?;
        // These go into the path of a request.
        let is_name = |part: &str| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        };
        (is_name(owner) && is_name(name)).then(|| Self {
            owner: owner.to_ascii_lowercase(),
            name: name.to_ascii_lowercase(),
        })
    }

    /// The user or organisation that it belongs to.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// Its name, without the owner's.
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl fmt::Display for Repository {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// What a link leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// A pull request.
    PullRequest,
    /// An issue.
    Issue,
}

/// Names one pull request or issue.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Reference {
    /// The repository it is in.
    pub repository: Repository,
    /// Which of the two it is.
    pub kind: LinkKind,
    /// Its number there.
    pub number: u64,
}

impl Reference {
    /// What the page at `url` is about. It is `None` when that is no pull request or issue.
    pub fn parse(url: &str) -> Option<Self> {
        let url = url.trim();
        let rest = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))?;
        let (host, path) = rest.split_once('/')?;
        let host = host.to_ascii_lowercase();
        if host.strip_prefix("www.").unwrap_or(&host) != GITHUB {
            return None;
        }
        let path = path.split(['?', '#']).next()?;
        let mut parts = path.split('/');
        let (owner, name) = (parts.next()?, parts.next()?);
        let repository = Repository::parse(&format!("{owner}/{name}"))?;
        let kind = match parts.next()? {
            "pull" => LinkKind::PullRequest,
            "issues" => LinkKind::Issue,
            _ => return None,
        };
        let number = parts.next()?;
        // `parse` would take a sign.
        if !number.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        // SQLite has signed integers only.
        let number = number.parse::<u32>().ok().filter(|&number| number > 0)?;
        Some(Self {
            repository,
            kind,
            number: number.into(),
        })
    }

    /// The URL of its page.
    pub fn url(&self) -> String {
        let kind = match self.kind {
            LinkKind::PullRequest => "pull",
            LinkKind::Issue => "issues",
        };
        format!(
            "https://{GITHUB}/{}/{kind}/{}",
            self.repository, self.number
        )
    }
}

/// What a forge says about a pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    /// Its number in its repository.
    pub number: u64,
    /// The URL of its page.
    pub url: String,
    /// Its title.
    pub title: String,
    /// Where it stands.
    pub state: PullRequestState,
    /// When it merged or closed, if it has.
    pub closed_at: Option<Timestamp>,
    /// The branch name of the pull request's head, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_branch: Option<String>,
    /// The commit SHA at the tip of the pull request's head branch, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    /// Whether it is ready to merge. Only an open one has this, and only where Steady could ask.
    pub readiness: Option<Readiness>,
}

impl PullRequest {
    /// Whether it can still merge.
    pub fn is_open(&self) -> bool {
        matches!(self.state, PullRequestState::Open | PullRequestState::Draft)
    }
}

/// How far an open pull request is from being merged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Readiness {
    /// The names of the checks that failed.
    pub failing_checks: Vec<String>,
    /// What its reviews come to, if it needs any.
    pub review_decision: Option<ReviewDecision>,
    /// Whether it merges cleanly.
    pub mergeability: Mergeability,
}

/// What a forge says about an issue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    /// Its number in its repository.
    pub number: u64,
    /// The URL of its page.
    pub url: String,
    /// Its title.
    pub title: String,
    /// Where it stands.
    pub state: IssueState,
}

/// What a forge says about what a link leads to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Item {
    /// It is a pull request.
    PullRequest(PullRequest),
    /// It is an issue.
    Issue(Issue),
    /// There is nothing there, or this Environment's login can't see it.
    Missing,
}

/// What Steady asks of a forge. Each method blocks until there is an answer.
///
/// Whatever else needs the forge, such as the requests of `stead`'s pages, adds its methods here.
pub trait Forge: Send + Sync {
    /// The pull requests in `repository` from the branch `branch` of `head_owner`'s repository,
    /// whatever their state, with the last updated one first. None has its
    /// [readiness](PullRequest::readiness).
    fn pull_requests_from(
        &self,
        repository: &Repository,
        head_owner: &str,
        branch: &str,
    ) -> Result<Vec<PullRequest>, ForgeError>;

    /// The pull request `number` in `repository`.
    fn pull_request(&self, repository: &Repository, number: u64)
    -> Result<PullRequest, ForgeError>;

    /// The pull request `number` in `repository`, without asking for open-PR readiness checks.
    fn pull_request_summary(
        &self,
        repository: &Repository,
        number: u64,
    ) -> Result<PullRequest, ForgeError> {
        self.pull_request(repository, number)
    }

    /// The issue `number` in `repository`.
    fn issue(&self, repository: &Repository, number: u64) -> Result<Issue, ForgeError>;
}

/// Why a forge didn't answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForgeError {
    /// This Environment has no login for it.
    NoLogin,
    /// Too many requests were made. The next ones fail until then.
    RateLimited {
        /// When it takes requests again.
        until: Timestamp,
    },
    /// It refused the request, as it does for something that isn't there or that the login can't
    /// see.
    Refused {
        /// The HTTP status.
        status: u16,
        /// Its own words.
        message: String,
    },
    /// It couldn't be reached, or its answer made no sense.
    Failed(String),
}

impl ForgeError {
    /// Whether what was asked about isn't there for this Environment's login, rather than the
    /// forge being out of reach for now.
    pub fn is_missing(&self) -> bool {
        matches!(self, Self::Refused { status, .. } if matches!(status, 403 | 404 | 410))
    }
}

impl fmt::Display for ForgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoLogin => {
                f.write_str("there is no GitHub login here; run `gh auth login` or set GH_TOKEN")
            }
            Self::RateLimited { until } => {
                write!(f, "GitHub takes no more requests until {until}")
            }
            Self::Refused { status, message } => {
                write!(f, "GitHub refused the request ({status}): {message}")
            }
            Self::Failed(reason) => write!(f, "GitHub didn't answer: {reason}"),
        }
    }
}

impl std::error::Error for ForgeError {}

/// Answers a `thread_link`. Only the owner sends requests, so the Thread owns a pull request that
/// is linked by one.
pub fn link(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    url: &str,
    now: Timestamp,
) -> rusqlite::Result<Outcome> {
    let Some(reference) = Reference::parse(url) else {
        return Ok(refuse(
            ErrorCode::InvalidLink,
            "the url isn't the page of a pull request or an issue on GitHub",
        ));
    };
    if db_threads::state(tx, thread_id)?.is_none() {
        return Ok(refuse(ErrorCode::UnknownThread, "there is no such Thread"));
    }
    links::link(tx, thread_id, &reference, LinkedBy::Owner, now)?;
    Ok(Outcome::Result(ResponseBody::ThreadLinked))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reference_is_read_from_any_page_of_a_pull_request_or_issue() {
        let read = |url| Reference::parse(url).map(|reference| reference.url());
        for (url, expected) in [
            (
                "https://github.com/Soodoh/Stead/pull/57",
                "https://github.com/soodoh/stead/pull/57",
            ),
            (
                " http://www.GitHub.com/soodoh/stead/pull/57/files?w=1#diff ",
                "https://github.com/soodoh/stead/pull/57",
            ),
            (
                "https://github.com/a/b.c/issues/9#issuecomment-1",
                "https://github.com/a/b.c/issues/9",
            ),
        ] {
            assert_eq!(read(url).as_deref(), Some(expected), "{url}");
        }
        for url in [
            "",
            "github.com/soodoh/stead/pull/57",
            "https://gitlab.com/soodoh/stead/pull/57",
            "https://github.com.evil.example/soodoh/stead/pull/57",
            "https://github.com/soodoh/stead",
            "https://github.com/soodoh/stead/pulls",
            "https://github.com/soodoh/stead/pull/",
            "https://github.com/soodoh/stead/pull/0",
            "https://github.com/soodoh/stead/pull/+5",
            "https://github.com/soodoh/stead/pull/57x",
            "https://github.com/../stead/pull/57",
            "https://github.com/soodoh/st%2fead/pull/57",
        ] {
            assert_eq!(read(url), None, "{url}");
        }
    }

    #[test]
    fn only_a_remote_on_github_is_a_repository() {
        let read = |url| Repository::from_remote(url).map(|repository| repository.to_string());
        assert_eq!(
            read("github.com/soodoh/stead").as_deref(),
            Some("soodoh/stead")
        );
        for url in [
            "gitlab.com/soodoh/stead",
            "github.community/soodoh/stead",
            "github.com/soodoh/stead/extra",
            "github.com/soodoh",
            "file:///code/stead",
        ] {
            assert_eq!(read(url), None, "{url}");
        }
    }
}
