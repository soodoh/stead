//! A GitHub in this process: an HTTP server that answers with what a test sets, or with what GitHub
//! was [recorded](recording) to answer, with ETags, and a record of the requests that it got and of
//! what they [wrote](FakeGitHub::writes).
#![allow(dead_code, reason = "each test binary uses only some of these helpers")]

use std::collections::BTreeMap;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use serde_json::{Value, json};

/// The login that it takes.
pub const TOKEN: &str = "gho_fake_token";

/// The body of an answer that GitHub gave, from `tests/fixtures/github/<name>.json`.
pub fn recording(name: &str) -> Value {
    let fixtures = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/github");
    let text = fs::read_to_string(format!("{fixtures}/{name}.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

/// One request, and how it was answered.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    /// The path without the query. For GraphQL it is `graphql`, or `graphql #<number>` when a
    /// number is asked about.
    pub path: String,
    /// What it sent, or `null`.
    pub body: Value,
    /// The branch asked about, as `owner:name`.
    pub head: Option<String>,
    pub authorization: Option<String>,
    pub status: u16,
}

/// An answer to GraphQL requests whose query has `field` in it and whose variables include
/// `variables`.
struct GraphQlAnswer {
    field: String,
    variables: Value,
    answer: Value,
}

#[derive(Default)]
struct State {
    /// Each pull request as REST has it, by `owner/name` and number.
    pull_requests: BTreeMap<(String, u64), Value>,
    /// What GraphQL says about one, by its number.
    readiness: BTreeMap<u64, Value>,
    issues: BTreeMap<(String, u64), Value>,
    /// The answers that are set for a method and path.
    answers: BTreeMap<(String, String), Value>,
    graphql_answers: Vec<GraphQlAnswer>,
    /// The headers of a refusal for too many requests.
    limit: Option<String>,
    requests: Vec<Request>,
}

pub struct FakeGitHub {
    state: Arc<Mutex<State>>,
    pub url: String,
}

impl FakeGitHub {
    /// Starts it. Its thread ends with the test's process.
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State::default()));
        let served = Arc::clone(&state);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = serve(stream, &served);
            }
        });
        Self { state, url }
    }

    /// Has an open pull request from `head`, which is `owner:branch`.
    pub fn open(&self, repository: &str, number: u64, head: &str) {
        let (owner, branch) = head.split_once(':').unwrap();
        let pull_request = json!({
            "number": number,
            "html_url": format!("https://github.com/{repository}/pull/{number}"),
            "title": format!("feat: number {number}"),
            "state": "open",
            "draft": false,
            "merged_at": null,
            "closed_at": null,
            "head": { "ref": branch, "user": { "login": owner } },
        });
        let key = (repository.to_lowercase(), number);
        self.lock().pull_requests.insert(key, pull_request);
    }

    /// Changes fields of a pull request.
    pub fn change(&self, repository: &str, number: u64, fields: Value) {
        let mut state = self.lock();
        let key = (repository.to_lowercase(), number);
        let pull_request = state.pull_requests.get_mut(&key).unwrap();
        for (name, value) in fields.as_object().unwrap() {
            pull_request[name] = value.clone();
        }
    }

    /// Merges a pull request at `at`, such as `2023-11-14T23:00:00Z`.
    pub fn merge(&self, repository: &str, number: u64, at: &str) {
        let fields = json!({ "state": "closed", "merged_at": at, "closed_at": at });
        self.change(repository, number, fields);
    }

    /// Closes a pull request without merging at `at`, such as `2023-11-14T23:00:00Z`.
    pub fn close(&self, repository: &str, number: u64, at: &str) {
        let fields = json!({ "state": "closed", "merged_at": null, "closed_at": at });
        self.change(repository, number, fields);
    }

    /// Records the tip commit SHA of a pull request's head branch.
    pub fn set_head_sha(&self, repository: &str, number: u64, sha: &str) {
        let mut state = self.lock();
        let key = (repository.to_lowercase(), number);
        let pull_request = state.pull_requests.get_mut(&key).unwrap();
        pull_request["head"]["sha"] = json!(sha);
    }

    /// Sets what GraphQL says about a pull request: its `mergeable`, `reviewDecision` and checks.
    pub fn set_readiness(&self, number: u64, mergeable: &str, review: Value, checks: Value) {
        let readiness = json!({
            "mergeable": mergeable,
            "reviewDecision": review,
            "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "contexts": {
                "pageInfo": { "hasNextPage": false, "endCursor": null },
                "nodes": checks,
            } } } }] },
        });
        self.lock().readiness.insert(number, readiness);
    }

    pub fn set_issue(&self, repository: &str, number: u64, title: &str, state: &str) {
        let issue = json!({
            "number": number,
            "html_url": format!("https://github.com/{repository}/issues/{number}"),
            "title": title,
            "state": state,
        });
        let key = (repository.to_lowercase(), number);
        self.lock().issues.insert(key, issue);
    }

    /// Answers `method path` with `answer` from now on, whatever its query is. This goes before
    /// what [`open`](Self::open) and [`set_issue`](Self::set_issue) set there.
    pub fn answer(&self, method: &str, path: &str, answer: Value) {
        let key = (method.to_owned(), path.to_lowercase());
        self.lock().answers.insert(key, answer);
    }

    /// Answers a GraphQL request with `answer`, if its query has `field` in it and its variables
    /// include `variables`. The one that was set last goes first.
    pub fn answer_graphql(&self, field: &str, variables: Value, answer: Value) {
        self.lock().graphql_answers.push(GraphQlAnswer {
            field: field.to_owned(),
            variables,
            answer,
        });
    }

    /// Refuses every request with these headers, or takes them again.
    pub fn limit(&self, headers: Option<&str>) {
        self.lock().limit = headers.map(str::to_owned);
    }

    pub fn requests(&self) -> Vec<Request> {
        self.lock().requests.clone()
    }

    /// The method, path and body of each request that was to change something: every REST request
    /// but a `GET`, and every GraphQL mutation. One that was refused is here too.
    pub fn writes(&self) -> Vec<(String, String, Value)> {
        let is_write = |it: &Request| match it.body["query"].as_str() {
            Some(query) if it.path.starts_with("graphql") => is_mutation(query),
            _ => it.method != "GET",
        };
        let writes = self.requests().into_iter().filter(is_write);
        writes.map(|it| (it.method, it.path, it.body)).collect()
    }

    /// How each request for `path` was answered.
    pub fn answers_to(&self, path: &str) -> Vec<u16> {
        let requests = self.requests();
        let same = requests.iter().filter(|request| request.path == path);
        same.map(|request| request.status).collect()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn serve(stream: TcpStream, state: &Mutex<State>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut start = line.split(' ');
    let method = start.next().unwrap_or_default().to_owned();
    let target = start.next().unwrap_or_default().to_owned();
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let Some((name, value)) = line.trim_end().split_once(": ") else {
            break;
        };
        headers.insert(name.to_ascii_lowercase(), value.to_owned());
    }
    let length = headers.get("content-length");
    let mut body = vec![0; length.map_or(0, |length| length.parse().unwrap())];
    reader.read_exact(&mut body)?;
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();

    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let head = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("head="))
        .map(percent_decode);
    let mut path = path.to_owned();
    let (mut status, answer) = if path == "/graphql" {
        let number = body["variables"]["number"].as_u64();
        path = number.map_or_else(
            || "graphql".to_owned(),
            |number| format!("graphql #{number}"),
        );
        (200, ask_graphql(&state, &body))
    } else {
        let set = state.answers.get(&(method.clone(), path.to_lowercase()));
        let found = set.cloned().or_else(|| {
            let is_read = method == "GET";
            is_read.then(|| look_up(&state, &path, head.as_deref()))?
        });
        found.map_or((404, json!({ "message": "Not Found" })), |it| (200, it))
    };
    let mut answer = answer.to_string();
    let mut extra = String::new();
    if status == 200 && method == "GET" {
        let mut hasher = DefaultHasher::new();
        answer.hash(&mut hasher);
        let etag = format!("\"{:x}\"", hasher.finish());
        extra = format!("ETag: {etag}\r\n");
        if headers.get("if-none-match") == Some(&etag) {
            (status, answer) = (304, String::new());
        }
    }
    if headers.get("authorization") != Some(&format!("Bearer {TOKEN}")) {
        (status, answer) = (401, json!({ "message": "Bad credentials" }).to_string());
    }
    if let Some(limit) = &state.limit {
        extra = format!("{limit}\r\n");
        (status, answer) = (403, json!({ "message": "Slow down" }).to_string());
    }
    state.requests.push(Request {
        method,
        path,
        body,
        head,
        authorization: headers.remove("authorization"),
        status,
    });
    drop(state);
    let length = answer.len();
    write!(
        reader.get_mut(),
        "HTTP/1.1 {status} Whatever\r\nConnection: close\r\nContent-Length: {length}\r\n{extra}\r\n{answer}"
    )
}

/// What GraphQL answers `asked`: what is set for it, or else what is set about a pull request.
fn ask_graphql(state: &State, asked: &Value) -> Value {
    let query = asked["query"].as_str().unwrap_or_default();
    let variables = &asked["variables"];
    let is_for_it = |it: &&GraphQlAnswer| {
        let mut wanted = it.variables.as_object().into_iter().flatten();
        query.contains(&it.field) && wanted.all(|(name, value)| &variables[name] == value)
    };
    if let Some(set) = state.graphql_answers.iter().rev().find(is_for_it) {
        return set.answer.clone();
    }
    let number = variables["number"].as_u64();
    let Some(number) = number.filter(|_| !is_mutation(query)) else {
        return json!({ "errors": [{ "type": "NOT_FOUND", "message": "Not Found" }] });
    };
    let readiness = state.readiness.get(&number).cloned();
    let readiness = readiness.unwrap_or_else(|| json!({ "mergeable": "UNKNOWN" }));
    json!({ "data": { "repository": { "pullRequest": readiness } } })
}

/// Whether a GraphQL document changes something. Fragments and comments can go before the word.
fn is_mutation(query: &str) -> bool {
    let mut lines = query.lines();
    lines.any(|line| line.trim_start().starts_with("mutation"))
}

/// What there is at `path`: the pull requests from `head`, a pull request, or an issue.
fn look_up(state: &State, path: &str, head: Option<&str>) -> Option<Value> {
    let parts: Vec<&str> = path.strip_prefix("/repos/")?.split('/').collect();
    let repository = parts.get(..2)?.join("/").to_lowercase();
    match parts[2..] {
        ["pulls"] => {
            let of_head = |it: &&Value| {
                let (owner, branch) = (&it["head"]["user"]["login"], &it["head"]["ref"]);
                head.and_then(|head| head.split_once(':'))
                    .is_some_and(|(login, name)| {
                        branch == name && owner.as_str().unwrap().eq_ignore_ascii_case(login)
                    })
            };
            let all = state.pull_requests.iter();
            let here = all.filter(|((of, _), _)| *of == repository);
            Some(here.map(|(_, it)| it).filter(of_head).cloned().collect())
        }
        ["pulls", number] => {
            let key = (repository, number.parse().ok()?);
            state.pull_requests.get(&key).cloned()
        }
        ["issues", number] => {
            let key = (repository, number.parse().ok()?);
            state.issues.get(&key).cloned()
        }
        _ => None,
    }
}

fn percent_decode(text: &str) -> String {
    let mut bytes = Vec::new();
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        if byte == b'%' {
            let digits = [rest.next().unwrap(), rest.next().unwrap()];
            let digits = str::from_utf8(&digits).unwrap();
            bytes.push(u8::from_str_radix(digits, 16).unwrap());
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).unwrap()
}
