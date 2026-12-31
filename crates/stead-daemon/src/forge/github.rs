//! GitHub, through its REST and GraphQL APIs.
//!
//! The login is whatever `GH_TOKEN` or `gh auth token` gives when it is needed. It is never written
//! anywhere. A REST answer is kept in memory with its ETag, so that asking for it again costs
//! nothing of GitHub's rate limit while it is unchanged. GraphQL has no ETags, so only what REST
//! doesn't have is asked there: the review decision, and the checks in one request.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::fmt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use stead_protocol::Timestamp;
use stead_protocol::forge::{IssueState, Mergeability, ReviewDecision};
use stead_protocol::git_status::PullRequestState;
use ureq::config::RedirectAuthHeaders;
use ureq::http::Response;
use ureq::{Agent, Body};

use super::{Forge, ForgeError, GITHUB, Issue, PullRequest, Readiness, Repository};
use crate::connections::Clock;
use crate::profile::{Variables, find_on_path};
use crate::projects::git::run_cancellable;
use crate::upgrade::Upgrader;

/// The base URL of GitHub's API.
pub const API: &str = "https://api.github.com";

/// The version of the REST API that this speaks.
const API_VERSION: &str = "2022-11-28";

/// How long one request may take. Steady waits for it when it stops.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// How long `gh auth token` may take.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a login is used, or taken not to be there, before it is asked for again.
const LOGIN_MAX_AGE_MILLIS: i64 = 60 * 1000;

/// How long an answer that nobody asks for again is kept: longer than the slowest polling takes to
/// come back to it.
const ANSWER_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// How long to leave GitHub alone when it says there were too many requests: at least this long,
/// and never longer than its limits last.
const MIN_BACKOFF_MILLIS: i64 = 60 * 1000;
const MAX_BACKOFF_MILLIS: i64 = 60 * 60 * 1000;

/// The most pull requests from one branch that are looked at.
const PULL_REQUESTS_PER_BRANCH: &str = "10";

/// The most pages of 100 checks that are read.
const MAX_CHECK_PAGES: usize = 10;

/// What REST doesn't say about an open pull request.
const READINESS_QUERY: &str = "
query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      mergeable
      reviewDecision
      commits(last: 1) {
        nodes {
          commit {
            statusCheckRollup {
              contexts(first: 100, after: $after) {
                pageInfo { hasNextPage endCursor }
                nodes {
                  __typename
                  ... on CheckRun { name conclusion }
                  ... on StatusContext { context state }
                }
              }
            }
          }
        }
      }
    }
  }
}";

/// GitHub, as the login of this Environment sees it.
pub struct GitHub {
    agent: Agent,
    api: String,
    clock: Clock,
    variables: Variables,
    upgrader: Arc<Upgrader>,
    is_stopping: Arc<AtomicBool>,
    /// The login, or that there is none, and when that was found out.
    login: Mutex<Option<(Timestamp, Option<Token>)>>,
    /// The answers that have an ETag, by path and query.
    answers: Mutex<HashMap<String, Answer>>,
    /// Until when each API takes no requests.
    limits: Mutex<HashMap<Api, Timestamp>>,
}

/// Each has a rate limit of its own.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Api {
    Rest,
    GraphQl,
}

/// A login. It has no `Debug`, so that it can't end up in the log.
#[derive(Clone)]
pub(crate) struct Token(String);

/// Finds the login of the Environment that `variables` name. It runs `gh` where `GH_TOKEN`
/// doesn't give one.
pub(crate) fn find_login(
    variables: &Variables,
    upgrader: &Upgrader,
    is_stopping: &dyn Fn() -> bool,
) -> Option<Token> {
    let as_token = |text: &str| {
        let text = text.trim();
        (!text.is_empty()).then(|| Token(text.to_owned()))
    };
    let variable = variables("GH_TOKEN");
    if let Some(token) = variable
        .as_deref()
        .and_then(OsStr::to_str)
        .and_then(as_token)
    {
        return Some(token);
    }
    let path = variables("PATH")?;
    let mut gh = Command::new(find_on_path("gh", &path)?);
    gh.args(["auth", "token", "--hostname", GITHUB])
        .stdin(Stdio::null());
    if let Some(home) = variables("HOME") {
        gh.env("HOME", home);
    }
    let printed = run_cancellable(
        gh,
        "gh auth token",
        Some(Instant::now() + LOGIN_TIMEOUT),
        true,
        Some(upgrader),
        is_stopping,
    );
    match printed {
        Ok(printed) => as_token(&String::from_utf8_lossy(&printed)),
        Err(error) => {
            tracing::debug!(%error, "gh has no login");
            None
        }
    }
}

/// An answer that is still good while GitHub says so.
struct Answer {
    etag: String,
    /// What Steady reads of it, as JSON.
    body: String,
    last_used: Instant,
}

impl GitHub {
    /// GitHub at the base URL `api`, with a login from the environment that `variables` name.
    /// Nothing new is begun once `is_stopping`.
    pub fn new(
        api: &str,
        clock: Clock,
        variables: Variables,
        upgrader: Arc<Upgrader>,
        is_stopping: Arc<AtomicBool>,
    ) -> Self {
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            // A repository that was renamed or moved answers with its new place.
            .redirect_auth_headers(RedirectAuthHeaders::SameHost)
            .user_agent("steady")
            .build();
        Self {
            agent: config.into(),
            api: api.trim_end_matches('/').to_owned(),
            clock,
            variables,
            upgrader,
            is_stopping,
            login: Mutex::default(),
            answers: Mutex::default(),
            limits: Mutex::default(),
        }
    }

    /// Asks the REST API for `path`, unless what it last said is still good.
    fn get<T: Serialize + DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, ForgeError> {
        let token = self.ready(Api::Rest)?;
        let key = format!("{path} {query:?}");
        let mut request = self
            .agent
            .get(format!("{}{path}", self.api))
            .query_pairs(query.iter().copied())
            .header("authorization", format!("Bearer {}", token.0))
            .header("accept", "application/vnd.github+json")
            .header("x-github-api-version", API_VERSION);
        if let Some(answer) = lock(&self.answers).get(&key) {
            request = request.header("if-none-match", &answer.etag);
        }
        let mut response = request.call().map_err(unreachable)?;
        if response.status() == 304
            && let Some(answer) = lock(&self.answers).get_mut(&key)
        {
            answer.last_used = Instant::now();
            return serde_json::from_str(&answer.body).map_err(nonsense);
        }
        let body = self.read(Api::Rest, &mut response)?;
        let value: T = serde_json::from_slice(&body).map_err(nonsense)?;
        let mut answers = lock(&self.answers);
        answers.retain(|_, answer| answer.last_used.elapsed() < ANSWER_MAX_AGE);
        if let Some(etag) = header(&response, "etag") {
            let answer = Answer {
                etag: etag.to_owned(),
                body: serde_json::to_string(&value).map_err(nonsense)?,
                last_used: Instant::now(),
            };
            answers.insert(key, answer);
        }
        Ok(value)
    }

    /// Asks the GraphQL API `query`, and returns its `data`.
    fn query(&self, query: &str, variables: &Value) -> Result<Value, ForgeError> {
        let token = self.ready(Api::GraphQl)?;
        let body = json!({ "query": query, "variables": variables }).to_string();
        let mut response = self
            .agent
            .post(format!("{}/graphql", self.api))
            .header("authorization", format!("Bearer {}", token.0))
            .content_type("application/json")
            .send(&body)
            .map_err(unreachable)?;
        let answer = self.read(Api::GraphQl, &mut response)?;
        let mut answer: Value = serde_json::from_slice(&answer).map_err(nonsense)?;
        let Some(error) = answer.pointer("/errors/0") else {
            return Ok(answer["data"].take());
        };
        // This API refuses with a status of 200.
        if error["type"] == "RATE_LIMITED" {
            return Err(self.limited(Api::GraphQl, &response));
        }
        Err(ForgeError::Refused {
            status: response.status().as_u16(),
            message: error["message"].as_str().unwrap_or_default().to_owned(),
        })
    }

    /// The login, once it is clear that `api` can be asked.
    fn ready(&self, api: Api) -> Result<Token, ForgeError> {
        if self.is_stopping.load(Ordering::SeqCst) {
            return Err(ForgeError::Failed("Steady is stopping".to_owned()));
        }
        let until = lock(&self.limits).get(&api).copied();
        if let Some(until) = until.filter(|&until| (self.clock)() < until) {
            return Err(ForgeError::RateLimited { until });
        }
        let now = (self.clock)();
        let mut login = lock(&self.login);
        let token = match &*login {
            Some((since, token))
                if (0..LOGIN_MAX_AGE_MILLIS)
                    .contains(&(now.unix_millis() - since.unix_millis())) =>
            {
                token.clone()
            }
            _ => {
                let is_stopping = || self.is_stopping.load(Ordering::SeqCst);
                let token = find_login(&self.variables, &self.upgrader, &is_stopping);
                *login = Some((now, token.clone()));
                token
            }
        };
        token.ok_or(ForgeError::NoLogin)
    }

    /// The body of a response, unless it is a refusal.
    fn read(&self, api: Api, response: &mut Response<Body>) -> Result<Vec<u8>, ForgeError> {
        let body = response.body_mut().read_to_vec().map_err(unreachable)?;
        let status = response.status();
        if status.is_success() {
            return Ok(body);
        }
        let message = serde_json::from_slice::<Value>(&body).ok();
        let message = message.and_then(|body| Some(body.get("message")?.as_str()?.to_owned()));
        let message = message.unwrap_or_default();
        let is_limit = header(response, "x-ratelimit-remaining") == Some("0")
            || header(response, "retry-after").is_some()
            || message.contains("rate limit");
        if status == 429 || (status == 403 && is_limit) {
            return Err(self.limited(api, response));
        }
        if status == 401 {
            // The next request asks for the login again.
            *lock(&self.login) = None;
        }
        Err(ForgeError::Refused {
            status: status.as_u16(),
            message,
        })
    }

    /// Leaves `api` alone for as long as `response` asks for.
    fn limited(&self, api: Api, response: &Response<Body>) -> ForgeError {
        let now = (self.clock)().unix_millis();
        let number = |name| header(response, name)?.parse::<i64>().ok();
        let until = number("retry-after")
            .map(|seconds| now.saturating_add(seconds.saturating_mul(1000)))
            .or_else(|| Some(number("x-ratelimit-reset")?.saturating_mul(1000)))
            .unwrap_or(now)
            .clamp(now + MIN_BACKOFF_MILLIS, now + MAX_BACKOFF_MILLIS);
        let until = Timestamp::from_unix_millis(until).expect("an hour from now is a time");
        lock(&self.limits).insert(api, until);
        tracing::warn!(%until, "GitHub's rate limit is reached");
        ForgeError::RateLimited { until }
    }

    /// Asks what REST doesn't say about an open pull request.
    fn readiness(&self, repository: &Repository, number: u64) -> Result<Readiness, ForgeError> {
        let mut readiness = Readiness {
            failing_checks: Vec::new(),
            review_decision: None,
            mergeability: Mergeability::Unknown,
        };
        let mut after = Value::Null;
        for _ in 0..MAX_CHECK_PAGES {
            let variables = json!({
                "owner": repository.owner(),
                "name": repository.name(),
                "number": number,
                "after": after,
            });
            let data = self.query(READINESS_QUERY, &variables)?;
            let pull_request = &data["repository"]["pullRequest"];
            readiness.review_decision = match pull_request["reviewDecision"].as_str() {
                Some("APPROVED") => Some(ReviewDecision::Approved),
                Some("CHANGES_REQUESTED") => Some(ReviewDecision::ChangesRequested),
                Some("REVIEW_REQUIRED") => Some(ReviewDecision::ReviewRequired),
                _ => None,
            };
            readiness.mergeability = match pull_request["mergeable"].as_str() {
                Some("MERGEABLE") => Mergeability::Mergeable,
                Some("CONFLICTING") => Mergeability::Conflicting,
                _ => Mergeability::Unknown,
            };
            // There is no rollup without checks.
            let checks =
                &pull_request["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["contexts"];
            for check in checks["nodes"].as_array().into_iter().flatten() {
                if let Some(name) = failing(check)
                    && !readiness.failing_checks.iter().any(|known| known == name)
                {
                    readiness.failing_checks.push(name.to_owned());
                }
            }
            if checks["pageInfo"]["hasNextPage"] != true {
                break;
            }
            after = checks["pageInfo"]["endCursor"].clone();
        }
        Ok(readiness)
    }
}

/// The name of `check`, if it failed. It is a check run, or a commit status.
fn failing(check: &Value) -> Option<&str> {
    let (name, result) = if check["__typename"] == "StatusContext" {
        (&check["context"], &check["state"])
    } else {
        (&check["name"], &check["conclusion"])
    };
    let has_failed = matches!(
        result.as_str()?,
        "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE"
    );
    name.as_str().filter(|_| has_failed)
}

/// A pull request as REST has it.
#[derive(Serialize, Deserialize)]
struct RestPullRequest {
    number: u64,
    html_url: String,
    title: String,
    state: IssueState,
    #[serde(default)]
    draft: bool,
    merged_at: Option<String>,
    closed_at: Option<String>,
    head: Head,
}

/// The branch that a pull request is from.
#[derive(Serialize, Deserialize)]
struct Head {
    #[serde(rename = "ref")]
    branch: String,
    /// The tip commit SHA of the head branch, when reported.
    #[serde(default)]
    sha: Option<String>,
    /// It is gone when its account is.
    user: Option<User>,
}

#[derive(Serialize, Deserialize)]
struct User {
    login: String,
}

impl RestPullRequest {
    fn into_pull_request(self) -> PullRequest {
        let state = match self.state {
            _ if self.merged_at.is_some() => PullRequestState::Merged,
            IssueState::Open if self.draft => PullRequestState::Draft,
            IssueState::Open => PullRequestState::Open,
            _ => PullRequestState::Closed,
        };
        PullRequest {
            number: self.number,
            url: self.html_url,
            title: self.title,
            state,
            closed_at: self.closed_at.as_deref().and_then(timestamp),
            head_branch: (!self.head.branch.is_empty()).then_some(self.head.branch),
            head_sha: self.head.sha.filter(|sha| !sha.is_empty()),
            readiness: None,
        }
    }
}

/// An issue as REST has it.
#[derive(Serialize, Deserialize)]
struct RestIssue {
    number: u64,
    html_url: String,
    title: String,
    state: IssueState,
}

impl Forge for GitHub {
    fn pull_requests_from(
        &self,
        repository: &Repository,
        head_owner: &str,
        branch: &str,
    ) -> Result<Vec<PullRequest>, ForgeError> {
        let head = format!("{head_owner}:{branch}");
        let query = [
            ("head", &*head),
            ("state", "all"),
            ("sort", "updated"),
            ("direction", "desc"),
            ("per_page", PULL_REQUESTS_PER_BRANCH),
        ];
        let mut found: Vec<RestPullRequest> =
            self.get(&format!("/repos/{repository}/pulls"), &query)?;
        // GitHub returns every pull request when it can't make sense of `head`.
        found.retain(|it| {
            it.head.branch == branch
                && it
                    .head
                    .user
                    .as_ref()
                    .is_some_and(|user| user.login.eq_ignore_ascii_case(head_owner))
        });
        Ok(found
            .into_iter()
            .map(RestPullRequest::into_pull_request)
            .collect())
    }

    fn pull_request(
        &self,
        repository: &Repository,
        number: u64,
    ) -> Result<PullRequest, ForgeError> {
        let mut found = self.pull_request_summary(repository, number)?;
        if found.is_open() {
            // Where it stands is worth having without this.
            found.readiness = self
                .readiness(repository, number)
                .inspect_err(|error| tracing::debug!(%repository, number, %error, "no readiness"))
                .ok();
        }
        Ok(found)
    }

    fn pull_request_summary(
        &self,
        repository: &Repository,
        number: u64,
    ) -> Result<PullRequest, ForgeError> {
        let found: RestPullRequest =
            self.get(&format!("/repos/{repository}/pulls/{number}"), &[])?;
        Ok(found.into_pull_request())
    }

    fn issue(&self, repository: &Repository, number: u64) -> Result<Issue, ForgeError> {
        let found: RestIssue = self.get(&format!("/repos/{repository}/issues/{number}"), &[])?;
        Ok(Issue {
            number: found.number,
            url: found.html_url,
            title: found.title,
            state: found.state,
        })
    }
}

/// A time as GitHub writes it: `2026-12-27T06:25:47Z`, without the milliseconds that Stead's have.
fn timestamp(text: &str) -> Option<Timestamp> {
    format!("{}.000Z", text.strip_suffix('Z')?).parse().ok()
}

fn header<'a>(response: &'a Response<Body>, name: &str) -> Option<&'a str> {
    response.headers().get(name)?.to_str().ok()
}

fn unreachable(error: ureq::Error) -> ForgeError {
    ForgeError::Failed(error.to_string())
}

fn nonsense(error: impl fmt::Display) -> ForgeError {
    ForgeError::Failed(error.to_string())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
