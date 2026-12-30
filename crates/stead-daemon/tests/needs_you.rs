//! Seam 1 tests for Needs you: what `stead-client` sees appear in the Environment index and leave
//! it.

mod common;

use std::fs;
use std::sync::Arc;

use common::claude::{FakeClaude, Follower};
use common::{Home, outcome, wait_for};
use rusqlite::Connection;
use serde_json::{Value, json};
use stead_client::Client;
use stead_daemon::database::{WriteTx, threads};
use stead_daemon::needs_you::{self, Content, Kind, NewItem, Owner, State};
use stead_daemon::profile::Profiles;
use stead_daemon::serve::{Options, RunningSteady};
use stead_daemon::session::{Requests, SteadyRequests};
use stead_fake_harness::{Action, ApprovalSpec, Scenario, TurnSpec};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};
use stead_protocol::server::Principal;
use stead_protocol::stream::SubscriptionId;
use stead_protocol::thread::RunId;
use stead_protocol::thread_log::{
    ApprovalOptionId, ChoiceId, HarnessRequestId, Item, ItemKind, PromptAnswer, PromptId,
};
use stead_protocol::{Timestamp, Ulid};

/// When every test's clock starts.
const START: &str = "2023-11-14T22:13:20.000Z";

fn options(home: &Home) -> Options {
    common::disable_auto_titles(home);
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

/// Requests wrapper that attributes mutating requests to a paired Device principal.
struct AsDevice(Ulid);

impl Requests for AsDevice {
    fn check(
        &self,
        body: &RequestBody,
        profiles: &Profiles,
        project_path: Option<&str>,
    ) -> Option<stead_protocol::request::RequestError> {
        SteadyRequests.check(body, profiles, project_path)
    }

    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        _: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.apply(tx, Principal::Device(self.0), body, profiles, repo, now)
    }

    fn answer(
        &self,
        connection: &Connection,
        principal: Principal,
        body: RequestBody,
    ) -> rusqlite::Result<Outcome> {
        SteadyRequests.answer(connection, principal, body)
    }
}

/// A client that watches the Needs you items in the Environment index.
struct NeedsYou {
    client: Client,
    subscription: SubscriptionId,
}

impl NeedsYou {
    fn of(home: &Home) -> Self {
        let (client, _) = home.connect();
        let subscription = client.subscribe_environment_index();
        Self {
            client,
            subscription,
        }
    }

    /// Waits until the items, each by its id, pass `ready`, and returns them.
    fn wait_until(
        &self,
        what: &str,
        ready: impl Fn(&[(String, Value)]) -> bool,
    ) -> Vec<(String, Value)> {
        wait_for(what, || {
            while self.client.events().try_recv().is_ok() {}
            let (cursor, records) = self.client.environment_index(self.subscription)?;
            // Without a cursor, the snapshot hasn't arrived.
            cursor?;
            let items: Vec<(String, Value)> = records
                .of_kind(needs_you::RECORD_KIND)
                .map(|(id, value)| (id.to_owned(), value.clone()))
                .collect();
            ready(&items).then_some(items)
        })
    }

    /// Waits for the only item there is.
    fn wait_for_one(&self) -> (String, Value) {
        self.wait_until("a Needs you item", |items| items.len() == 1)
            .remove(0)
    }

    fn wait_until_empty(&self) {
        self.wait_until("an empty Needs you", <[_]>::is_empty);
    }
}

fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("the request failed: {error:?}"),
    }
}

fn approval(request_id: &str) -> Action {
    Action::Approval(ApprovalSpec {
        request_id: Some(request_id.to_owned()),
        tool_use_id: "toolu_bash_1".to_owned(),
        tool_name: "Bash".to_owned(),
        title: Some("Run ls".to_owned()),
        decision_reason: Some("Runs a shell command".to_owned()),
        input: json!({ "command": "ls -la" }),
        permission_suggestions: Vec::new(),
        suppress_always_allow_rule: false,
        auto_mode_unchecked: false,
        options: Vec::new(),
        timeout_ms: Some(15_000),
    })
}

fn question(request_id: &str, header: &str) -> Action {
    Action::Question {
        request_id: Some(request_id.to_owned()),
        tool_use_id: "toolu_ask_1".to_owned(),
        questions: vec![json!({
            "header": header,
            "question": "Which environment?",
            "multiSelect": false,
            "options": [{ "label": "Dev" }, { "label": "Prod" }]
        })],
        timeout_ms: Some(15_000),
    }
}

/// A Turn that does `action`, for a `Bash` call, and then says it is done.
fn turn(action: Action) -> TurnSpec {
    TurnSpec::new()
        .with_action(Action::tool_use(
            "toolu_bash_1",
            "Bash",
            json!({ "command": "ls -la" }),
        ))
        .with_action(action)
        .with_action(Action::text(["Done."]))
}

/// Starts a Steady whose `claude` does `scenario`, and a Thread on it.
fn start(home: &Home, scenario: &Scenario) -> (FakeClaude, RunningSteady, Follower) {
    let claude = FakeClaude::install(home, scenario);
    let steady = home.start(options(home));
    let thread = Follower::of_a_new_thread(home);
    (claude, steady, thread)
}

fn request_item(items: &[Item]) -> Option<&Item> {
    items.iter().find(|item| {
        matches!(
            item.kind,
            ItemKind::ApprovalRequest { .. } | ItemKind::Question { .. }
        )
    })
}

fn allow(thread: &Follower, request_id: &str) -> RequestBody {
    RequestBody::ApprovalAnswer {
        thread_id: thread.thread_id.clone(),
        request_id: HarnessRequestId::new(request_id),
        option_id: ApprovalOptionId::new("allow"),
        message: None,
    }
}

#[test]
fn an_approval_is_in_needs_you_until_any_client_answers_it() {
    let home = Home::new();
    let device_id = Ulid::from_u128(0x0195_0000_0000_0000_0000_0000_0000_0042);
    let scenario = Scenario::claude().with_turn(turn(approval("req-1")));
    let _claude = FakeClaude::install(&home, &scenario);
    let _steady = home.start(Options {
        requests: Arc::new(AsDevice(device_id)),
        ..home.options()
    });
    let thread = Follower::of_a_new_thread(&home);
    let watched = NeedsYou::of(&home);
    watched.wait_until_empty();

    thread.send("List files");
    let (id, item) = watched.wait_for_one();
    let log = thread.wait_until("the approval", |items| request_item(items).is_some());
    assert_eq!(id, request_item(&log).unwrap().id.as_str());
    assert_eq!(
        item,
        json!({
            "kind": "approval",
            "title": "Run ls",
            "summary": "Runs a shell command",
            "thread_id": thread.thread_id.as_str(),
            "created_at": START,
            "state": "open",
            "request_id": "req-1",
            "tool_name": "Bash",
        })
    );

    // Another client (a paired Device) answers, and the first one sees the item go.
    let (other, _) = home.connect();
    assert_eq!(
        result(&other, allow(&thread, "req-1")),
        ResponseBody::ApprovalAnswered
    );
    watched.wait_until_empty();
    // The log keeps what was decided and which Device answered.
    let log = thread.wait_for_turns(1);
    let resolution = request_item(&log).unwrap().resolution.as_ref().unwrap();
    assert_eq!(resolution.answer["decision"], "allow_once");
    assert_eq!(
        resolution.device_id.as_ref().map(|id| id.as_str()),
        Some(device_id.to_string().as_str())
    );
}

#[test]
fn a_question_is_in_needs_you_until_it_is_answered_or_dismissed() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(turn(question("q-1", "Target")))
        .with_turn(turn(question("q-2", " ")));
    let (_claude, _steady, thread) = start(&home, &scenario);
    let watched = NeedsYou::of(&home);

    thread.send("Deploy");
    let (first, item) = watched.wait_for_one();
    assert_eq!(
        item,
        json!({
            "kind": "question",
            "title": "Target",
            "summary": "Which environment?",
            "thread_id": thread.thread_id.as_str(),
            "created_at": START,
            "state": "open",
            "request_id": "q-1",
        })
    );
    let answer = RequestBody::QuestionAnswer {
        thread_id: thread.thread_id.clone(),
        request_id: HarnessRequestId::new("q-1"),
        answers: vec![PromptAnswer {
            prompt_id: PromptId::new("1"),
            choices: vec![ChoiceId::new("1")],
            other: None,
        }],
    };
    assert_eq!(
        result(&thread.client, answer),
        ResponseBody::QuestionAnswered
    );
    watched.wait_until_empty();
    thread.wait_for_turns(1);

    thread.send("Again");
    let (second, item) = watched.wait_for_one();
    assert_ne!(first, second);
    // A blank header names nothing, so the question itself does.
    assert_eq!(item["title"], "Which environment?");
    let dismiss = RequestBody::QuestionDismiss {
        thread_id: thread.thread_id.clone(),
        request_id: HarnessRequestId::new("q-2"),
    };
    assert_eq!(
        result(&thread.client, dismiss),
        ResponseBody::QuestionDismissed
    );
    watched.wait_until_empty();
}

#[test]
fn a_request_leaves_needs_you_when_its_holder_is_lost() {
    let home = Home::new();
    let scenario = Scenario::claude().with_turn(turn(approval("req-lost")));
    let (claude, _steady, thread) = start(&home, &scenario);
    let watched = NeedsYou::of(&home);
    thread.send("Run it");
    watched.wait_for_one();

    let (holder_pid, _) = claude.launches()[0];
    // SAFETY: kill(2) has no memory effects.
    unsafe { libc::kill(holder_pid, libc::SIGKILL) };

    watched.wait_until_empty();
}

#[test]
fn a_request_leaves_needs_you_with_its_thread() {
    let home = Home::new();
    let scenario = Scenario::claude().with_turn(turn(approval("req-deleted")));
    let (_claude, steady, thread) = start(&home, &scenario);
    let watched = NeedsYou::of(&home);
    thread.send("Run it");
    watched.wait_for_one();

    let now = (home.options().clock)();
    let thread_id = thread.thread_id.clone();
    let deleted = steady
        .database()
        .write(move |tx| threads::delete(tx, &thread_id, now))
        .unwrap();
    assert!(deleted);

    watched.wait_until_empty();
}

#[test]
fn a_request_leaves_needs_you_when_its_turn_is_stopped_or_interrupted_to_send() {
    let home = Home::new();
    let scenario = Scenario::claude()
        .with_turn(turn(approval("req-stopped")))
        .with_turn(turn(question("q-stopped", "Target")))
        .with_turn(TurnSpec::new().with_action(Action::text(["Instead."])));
    let (_claude, _steady, thread) = start(&home, &scenario);
    let watched = NeedsYou::of(&home);

    thread.send("Run it");
    watched.wait_for_one();
    let stop = RequestBody::ThreadStop {
        thread_id: thread.thread_id.clone(),
    };
    assert_eq!(
        result(&thread.client, stop),
        ResponseBody::ThreadStopRequested
    );
    watched.wait_until_empty();
    thread.wait_for_turns(1);

    thread.send("Deploy");
    let (_, item) = watched.wait_for_one();
    assert_eq!(item["kind"], "question");
    let instead = RequestBody::ThreadInterruptAndSend {
        thread_id: thread.thread_id.clone(),
        text: "Do this instead".to_owned(),
    };
    assert!(matches!(
        result(&thread.client, instead),
        ResponseBody::ThreadSent { queued: false, .. }
    ));
    watched.wait_until_empty();
    thread.wait_for_turns(3);
}

#[test]
fn a_request_of_a_delegated_thread_leaves_needs_you_when_a_thread_above_is_stopped() {
    let home = Home::new();
    let scenario = Scenario::claude().with_turn(turn(approval("req-below")));
    let (_claude, steady, parent) = start(&home, &scenario);
    let child = Follower::of_a_new_thread(&home);
    // No request delegates yet.
    let delegated = json!({ "type": "delegated", "thread_id": parent.thread_id.as_str() });
    let (child_id, delegated) = (child.thread_id.clone(), delegated.to_string());
    steady
        .database()
        .write(move |tx| {
            tx.execute(
                "UPDATE threads SET parent = ?2 WHERE id = ?1",
                [child_id.as_str(), &delegated],
            )
        })
        .unwrap();
    let watched = NeedsYou::of(&home);
    child.send("Run it");
    let (_, item) = watched.wait_for_one();
    assert_eq!(item["thread_id"], child.thread_id.as_str());

    let stop = RequestBody::ThreadStop {
        thread_id: parent.thread_id.clone(),
    };
    assert_eq!(
        result(&parent.client, stop),
        ResponseBody::ThreadStopRequested
    );
    watched.wait_until_empty();
    let log = child.wait_for_turns(1);
    let resolution = request_item(&log).unwrap().resolution.as_ref().unwrap();
    assert_eq!(resolution.answer["decision"], "cancelled");
}

#[test]
fn an_open_request_keeps_its_item_over_a_restart_and_gets_one_it_lacks() {
    let home = Home::new();
    let scenario = Scenario::claude().with_turn(turn(approval("req-restart")));
    let (_claude, steady, thread) = start(&home, &scenario);
    let watched = NeedsYou::of(&home);
    thread.send("Run it");
    let before = watched.wait_for_one();
    drop(watched);
    let thread_id = thread.stop_with(steady);

    let steady = home.start(options(&home));
    assert_eq!(NeedsYou::of(&home).wait_for_one(), before);

    // As a database from before Needs you has it: an open request without an item.
    let now = home.options().clock;
    let id = before.0.clone();
    steady
        .database()
        .write(move |tx| needs_you::resolve(tx, &id, now()))
        .unwrap();
    drop(steady);

    let _steady = home.start(options(&home));
    let watched = NeedsYou::of(&home);
    assert_eq!(watched.wait_for_one(), before);
    let thread = Follower::follow(home.connect().0, thread_id);
    assert_eq!(
        result(&thread.client, allow(&thread, "req-restart")),
        ResponseBody::ApprovalAnswered
    );
    watched.wait_until_empty();
}

#[test]
fn a_settings_error_is_in_needs_you_until_a_valid_file_loads() {
    let home = Home::new();
    let config = home.paths().config;
    fs::create_dir_all(&config).unwrap();
    let file = config.join("steady.toml");
    fs::write(&file, "log = 1").unwrap();
    let _steady = home.start(options(&home));
    let watched = NeedsYou::of(&home);

    let (id, item) = watched.wait_for_one();
    assert_eq!(id, "settings_error");
    assert_eq!(
        item,
        json!({
            "kind": "settings_error",
            "title": "steady.toml was refused",
            "summary": "line 1: `log` has to be a table",
            "created_at": START,
            "state": "open",
            "file": file,
            "line": 1,
        })
    );

    // Another mistake is the same item, which says what is wrong now.
    home.advance_clock(std::time::Duration::from_secs(60));
    fs::write(&file, "\nworktree = 1").unwrap();
    let items = watched.wait_until("the second mistake", |items| {
        items.iter().any(|(_, item)| item["line"] == 2)
    });
    assert_eq!(items[0].0, "settings_error");
    assert_eq!(
        items[0].1["summary"],
        "line 2: `worktree` has to be a table"
    );
    assert_eq!(items[0].1["created_at"], START);

    // A TOML parse error updates the same item too.
    fs::write(&file, "\n\nlog = [").unwrap();
    let items = watched.wait_until("the parse error", |items| {
        items.iter().any(|(_, item)| item["line"] == 3)
    });
    assert_eq!(items[0].0, "settings_error");
    assert!(
        items[0].1["summary"]
            .as_str()
            .is_some_and(|summary| summary.starts_with("line 3: ")),
        "{}",
        items[0].1["summary"]
    );
    assert_eq!(items[0].1["created_at"], START);

    fs::write(&file, "log.level = \"info\"").unwrap();
    watched.wait_until_empty();
}

/// What #84 does with its own kinds, through the interface alone.
#[test]
fn another_kind_of_item_is_created_updated_and_resolved() {
    let home = Home::new();
    let steady = home.start(options(&home));
    let watched = NeedsYou::of(&home);
    let clock = home.options().clock;
    let ask = Kind::new("workflow_ask");

    let content = Content {
        title: "Ship it?".to_owned(),
        summary: None,
        details: [("choices".to_owned(), json!(["yes", "no"]))]
            .into_iter()
            .collect(),
    };
    let item = NewItem {
        id: "ask-1".to_owned(),
        kind: ask,
        owner: Owner::Run(RunId::new("run-1")),
        content,
    };
    let now = clock();
    steady
        .database()
        .write(move |tx| needs_you::create(tx, item, now))
        .unwrap()
        .unwrap();
    let (id, value) = watched.wait_for_one();
    assert_eq!(id, "ask-1");
    assert_eq!(
        value,
        json!({
            "kind": "workflow_ask",
            "title": "Ship it?",
            "run_id": "run-1",
            "created_at": START,
            "state": "open",
            "choices": ["yes", "no"],
        })
    );

    // Long and many-lined text is cut to one short line, and a detail can't pose as a field.
    let content = Content {
        title: format!("Still\nwaiting {}", "é".repeat(2_000)),
        summary: Some("x".repeat(10_000)),
        details: [("kind".to_owned(), json!("approval"))]
            .into_iter()
            .collect(),
    };
    let updated = steady
        .database()
        .write(move |tx| needs_you::update(tx, "ask-1", content, State::new("waiting"), now))
        .unwrap();
    assert_eq!(updated, Ok(true));
    let items = watched.wait_until("the change", |items| {
        items.iter().any(|(_, item)| item["state"] == "waiting")
    });
    let value = &items[0].1;
    assert_eq!(value["kind"], "workflow_ask");
    let title = value["title"].as_str().unwrap();
    assert!(title.starts_with("Still waiting é") && title.ends_with('…'));
    assert!(title.len() <= 1_024, "{}", title.len());
    assert!(value["summary"].as_str().unwrap().len() <= 4_096);

    let resolved = steady
        .database()
        .write(move |tx| needs_you::resolve(tx, "ask-1", now))
        .unwrap();
    assert!(resolved);
    watched.wait_until_empty();
}
