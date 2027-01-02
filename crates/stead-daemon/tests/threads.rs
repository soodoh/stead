//! Threads through `stead-client` against a real Steady: creating, listing, messaging and
//! interrupting them.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use common::{Home, next_event, outcome, wait_for};
use rusqlite::Connection;
use serde_json::{Value, json};
use stead_client::{Client, ClientEvent};
use stead_daemon::database::{Database, MIGRATIONS, WriteTx, threads};
use stead_daemon::profile::Profiles;
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_harness::{Command, CommandId};
use stead_protocol::request::{
    ErrorCode, MAX_MESSAGE_LEN, MAX_TITLE_LEN, Outcome, RequestBody, ResponseBody,
};
use stead_protocol::server::Principal;
use stead_protocol::stream::Cursor;
use stead_protocol::thread::{
    AccessLevel, RunId, THREAD_RECORD_KIND, Thread, ThreadParent, ThreadState,
};
use stead_protocol::thread_log::{Entry, Item, ItemId, ItemKind, Origin, ThreadId};
use stead_protocol::{Timestamp, UuidV7};

/// How the tests' Steady runs, answering the requests a released one does. Its Harness logs
/// everything it is sent, answers only the launch `initialize` and `get_settings` handshake so
/// prompts leave the adapter, and says nothing about Turns, so whatever is in a Thread log is
/// Steady's own. `get_settings` is the last request of the launch, and `cat` logs what follows
/// it: the shell's `read` takes a byte at a time, too slow for the longest message.
fn options(home: &Home) -> Options {
    home.install(
        r#"while IFS= read -r line; do
    printf '%s\n' "$line" >> "$0.stdin"
    id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
    case "$line" in
        *'"subtype":"initialize"'*)
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"claude_code_version":"2.1.348","commands":[],"models":[]}}}\n' "$id";;
        *'"subtype":"get_settings"'*)
            printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"applied":{"model":"claude-haiku-5-5","effort":"high"}}}}\n' "$id"
            exec cat >> "$0.stdin";;
    esac
done"#,
    );
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

/// The result of `body`, which must succeed.
fn result(client: &Client, body: RequestBody) -> ResponseBody {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Result(result) => result,
        Outcome::Error(error) => panic!("the request failed: {error:?}"),
    }
}

/// The code of the error `body` is refused with.
fn refusal(client: &Client, body: RequestBody) -> ErrorCode {
    let request = client.request(body);
    match outcome(client, request) {
        Outcome::Error(error) => error.code,
        Outcome::Result(result) => panic!("the request succeeded: {result:?}"),
    }
}

fn create_request(cwd: &str, title: Option<&str>) -> RequestBody {
    RequestBody::ThreadCreate {
        cwd: cwd.to_owned(),
        title: title.map(str::to_owned),
        options: None,
        workspace: None,
    }
}

fn create(client: &Client, title: Option<&str>) -> Thread {
    match result(client, create_request("/", title)) {
        ResponseBody::ThreadCreated { thread } => *thread,
        other => panic!("not a new Thread: {other:?}"),
    }
}

fn list(client: &Client) -> Vec<Thread> {
    match result(client, RequestBody::ThreadList) {
        ResponseBody::ThreadList { threads } => threads,
        other => panic!("not a list of Threads: {other:?}"),
    }
}

fn send_request(thread_id: &ThreadId, text: &str) -> RequestBody {
    RequestBody::thread_send(thread_id.clone(), text)
}

/// Sends the Thread a message, and returns the item it became.
fn send(client: &Client, thread_id: &ThreadId, text: &str) -> ItemId {
    sent(Outcome::Result(result(
        client,
        send_request(thread_id, text),
    )))
}

fn sent(outcome: Outcome) -> ItemId {
    match outcome {
        Outcome::Result(ResponseBody::ThreadSent { item_id, .. }) => item_id,
        other => panic!("the message wasn't accepted: {other:?}"),
    }
}

fn interrupt_request(thread_id: &ThreadId) -> RequestBody {
    RequestBody::ThreadInterrupt {
        thread_id: thread_id.clone(),
    }
}

/// The item Steady writes when it accepts a message.
fn accepted_message(id: ItemId, text: &str) -> Item {
    Item {
        id,
        turn_id: None,
        scope: None,
        session_index: 0,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind: ItemKind::UserMessage {
            text: text.to_owned(),
            attachments: Vec::new(),
            withdrawn: false,
            sender: None,
        },
    }
}

/// The items in the Thread's log, from a snapshot over a connection of its own.
fn logged(home: &Home, thread_id: &ThreadId) -> Vec<Item> {
    let (client, _) = home.connect();
    client.subscribe_thread_log(thread_id.clone(), None);
    loop {
        if let ClientEvent::ThreadLogSnapshot { items, .. } = next_event(&client) {
            return items.as_slice().to_vec();
        }
    }
}

/// The first `count` things the Harness was sent after the four requests it is opened with,
/// once they are there:
/// each prompt's text, or a control request's subtype.
fn received(home: &Home, count: usize) -> Vec<String> {
    let stdin = home.claude().with_extension("stdin");
    wait_for("what the Harness is sent", || {
        let sent = std::fs::read_to_string(&stdin).unwrap_or_default();
        let whole = &sent[..sent.rfind('\n')?];
        let received: Vec<String> = whole.lines().skip(4).map(prompt_or_control).collect();
        (received.len() >= count).then_some(received)
    })
}

fn prompt_or_control(line: &str) -> String {
    let sent: Value = serde_json::from_str(line).unwrap();
    let text = sent
        .pointer("/message/content/0/text")
        .or_else(|| sent.pointer("/request/subtype"));
    text.and_then(Value::as_str).unwrap().to_owned()
}

fn client_request_id() -> UuidV7 {
    "017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap()
}

#[test]
fn a_new_thread_is_idle_under_the_implicit_claude_profile() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = create(&client, Some("Fix the build"));
    assert_eq!(
        thread,
        Thread {
            id: thread.id.clone(),
            project_id: None,
            cwd: "/".to_owned(),
            title: Some("Fix the build".to_owned()),
            state: ThreadState::Idle,
            profile: "claude".to_owned(),
            model: None,
            effort: None,
            model_options: BTreeMap::new(),
            access_level: AccessLevel::FullAccess,
            plan_mode: false,
            parent: None,
        }
    );
    assert_eq!(create(&client, None).title, None);
}

#[test]
fn threads_are_listed_oldest_first_and_survive_a_restart() {
    let home = Home::new();
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    assert_eq!(list(&client), []);
    // The clock stands still, so the Threads' ids don't say which came first.
    let created: Vec<Thread> = (0..8)
        .map(|n| create(&client, Some(&format!("Thread {n}"))))
        .collect();
    assert_eq!(list(&client), created);
    drop(client);
    drop(steady);

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    assert_eq!(list(&client), created);
}

#[test]
fn a_thread_needs_a_directory_and_a_title_worth_showing() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let file = home.paths().database();
    for cwd in ["", ".", "/no/such/directory", file.to_str().unwrap()] {
        let request = create_request(cwd, None);
        assert_eq!(refusal(&client, request), ErrorCode::InvalidCwd, "{cwd:?}");
    }
    for title in ["", " \n", &"x".repeat(MAX_TITLE_LEN + 1)] {
        let request = create_request("/", Some(title));
        assert_eq!(refusal(&client, request), ErrorCode::InvalidTitle);
    }
    assert_eq!(list(&client), []);
}

#[test]
fn a_sent_message_reaches_every_subscriber_at_once() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (writer, _) = home.connect();
    let thread = create(&writer, None);
    let (viewer, _) = home.connect();
    let subscription_id = viewer.subscribe_thread_log(thread.id.clone(), None);
    assert_eq!(
        next_event(&viewer),
        ClientEvent::Subscribed { subscription_id }
    );
    let ClientEvent::ThreadLogSnapshot { items, .. } = next_event(&viewer) else {
        panic!("the subscription starts with a snapshot");
    };
    assert!(items.is_empty(), "a new Thread's log is empty");

    let item_id = send(&writer, &thread.id, "Hello");
    assert!(matches!(
        next_event(&viewer),
        ClientEvent::ThreadLogEntry { .. }
    ));
    let (_, items) = viewer.thread_log(subscription_id).unwrap();
    assert_eq!(items.as_slice(), [accepted_message(item_id, "Hello")]);
}

#[test]
fn a_thread_works_from_the_message_that_starts_its_turn() {
    let home = Home::new();
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = create(&client, None);
    let other = create(&client, None);
    send(&client, &thread.id, "Hello");
    let working = Thread {
        state: ThreadState::Working,
        ..thread
    };
    assert_eq!(list(&client), [working.clone(), other.clone()]);
    drop(client);
    drop(steady);

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    assert_eq!(list(&client), [working, other]);
}

#[test]
fn a_message_sent_again_under_its_id_is_accepted_once() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread_id = create(&client, None).id;
    // As after a reconnect that raced the first try: every connection sends it at once.
    let clients: Vec<Client> = (0..8).map(|_| home.connect().0).collect();
    let requests: Vec<_> = clients
        .iter()
        .map(|client| {
            let body = send_request(&thread_id, "Hello");
            client.request_with_client_request_id(body, Some(client_request_id()))
        })
        .collect();
    let mut item_ids: Vec<ItemId> = clients
        .iter()
        .zip(requests)
        .map(|(client, request)| sent(outcome(client, request)))
        .collect();
    item_ids.dedup();
    let [item_id] = item_ids.as_slice() else {
        panic!("every try gets the first one's answer: {item_ids:?}");
    };
    assert_eq!(
        logged(&home, &thread_id),
        [accepted_message(item_id.clone(), "Hello")]
    );
    // What is sent once more would come before this.
    result(&client, interrupt_request(&thread_id));
    assert_eq!(received(&home, 2), ["Hello", "interrupt"]);
}

/// Creates a Thread with each kind of parent, whatever it is asked. No request does yet.
struct CreatesChildren;

impl Requests for CreatesChildren {
    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        _: Principal,
        _: RequestBody,
        profiles: &Profiles,
        _: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let parents = [
            ThreadParent::Fork {
                thread_id: ThreadId::new("a"),
                item_id: ItemId::new("item"),
            },
            ThreadParent::Delegated {
                thread_id: ThreadId::new("a"),
            },
            ThreadParent::Step {
                run_id: RunId::new("run"),
                step: "review".to_owned(),
            },
        ];
        let mut created = Vec::new();
        for (at, parent) in parents.into_iter().enumerate() {
            let thread = Thread {
                id: ThreadId::new(format!("child-{at}")),
                project_id: None,
                cwd: "/".to_owned(),
                title: None,
                state: ThreadState::Idle,
                profile: "claude".to_owned(),
                model: None,
                effort: None,
                model_options: BTreeMap::new(),
                access_level: AccessLevel::Supervised,
                plan_mode: false,
                parent: Some(Box::new(parent)),
            };
            threads::create(tx, &thread, now)?;
            stead_daemon::threads::index::publish(tx, &thread.id, profiles, now)?;
            created.push(thread);
        }
        let thread = created.pop().expect("there are three");
        Ok(Outcome::Result(ResponseBody::ThreadCreated {
            thread: Box::new(thread),
        }))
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

#[test]
fn a_thread_keeps_what_it_was_started_from() {
    let home = Home::new();
    let _steady = home.start(Options {
        requests: Arc::new(CreatesChildren),
        ..options(&home)
    });
    let (client, _) = home.connect();
    let step = create(&client, None);
    let threads = list(&client);
    assert_eq!(threads[2], step);
    let parents: Vec<Value> = threads.iter().map(|thread| json!(thread.parent)).collect();
    assert_eq!(
        parents,
        [
            json!({ "type": "fork", "thread_id": "a", "item_id": "item" }),
            json!({ "type": "delegated", "thread_id": "a" }),
            json!({ "type": "step", "run_id": "run", "step": "review" }),
        ]
    );
    // Its record says which Run and Step it is of, and the others' don't.
    let index = client.subscribe_environment_index();
    let records = wait_for("the Environment index", || {
        while client.events().try_recv().is_ok() {}
        let (cursor, records) = client.environment_index(index)?;
        cursor.map(|_| records)
    });
    let origins: Vec<(Value, Value)> = threads
        .iter()
        .map(|thread| {
            let record = records.get(THREAD_RECORD_KIND, thread.id.as_str());
            let record = record.expect("every Thread has one");
            (record["run_id"].clone(), record["step"].clone())
        })
        .collect();
    assert_eq!(
        origins,
        [
            (Value::Null, Value::Null),
            (Value::Null, Value::Null),
            (json!("run"), json!("review")),
        ]
    );
}

/// Steady's requests over a database that fails once, after `thread_send` has made its
/// changes.
#[derive(Default)]
struct FailsOneSend {
    failed: AtomicBool,
}

impl Requests for FailsOneSend {
    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let is_send = matches!(body, RequestBody::ThreadSend { .. });
        let outcome = SteadyRequests.apply(tx, principal, body, profiles, repo, now)?;
        if is_send && !self.failed.swap(true, Ordering::SeqCst) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(outcome)
    }
}

#[test]
fn a_message_the_database_fails_leaves_no_half_of_itself_behind() {
    let home = Home::new();
    let _steady = home.start(Options {
        requests: Arc::new(FailsOneSend::default()),
        ..options(&home)
    });
    let (client, _) = home.connect();
    let thread_id = create(&client, None).id;
    let request = client.request(send_request(&thread_id, "Hello"));
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    // The client sends it again by itself.
    let item_id = sent(outcome(&client, request));
    assert_eq!(
        logged(&home, &thread_id),
        [accepted_message(item_id.clone(), "Hello")]
    );
    result(&client, interrupt_request(&thread_id));
    assert_eq!(received(&home, 2), ["Hello", "interrupt"]);
}

#[test]
fn a_message_needs_a_thread_and_text_that_fits_in_a_frame() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread_id = create(&client, None).id;
    let nowhere = ThreadId::new("01HF7YAT00NOSUCHTHREAD0000");
    assert_eq!(
        refusal(&client, send_request(&nowhere, "Hello")),
        ErrorCode::UnknownThread
    );
    let too_long = "x".repeat(MAX_MESSAGE_LEN + 1);
    for text in ["", " \n", &too_long] {
        assert_eq!(
            refusal(&client, send_request(&thread_id, text)),
            ErrorCode::InvalidMessage
        );
    }
    assert_eq!(logged(&home, &thread_id), []);
    assert_eq!(list(&client)[0].state, ThreadState::Idle);

    // JSON escapes a control character as six bytes, the most it ever needs.
    let longest = "\u{1}".repeat(MAX_MESSAGE_LEN);
    let item_id = send(&client, &thread_id, &longest);
    assert_eq!(
        logged(&home, &thread_id),
        [accepted_message(item_id, &longest)]
    );
    assert!(received(&home, 1) == [longest], "the Harness gets it whole");
}

#[test]
fn an_interrupt_follows_the_message_it_interrupts() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread_id = create(&client, None).id;
    send(&client, &thread_id, "Hello");
    for _ in 0..2 {
        let request = client.request_with_client_request_id(
            interrupt_request(&thread_id),
            Some(client_request_id()),
        );
        assert_eq!(
            outcome(&client, request),
            Outcome::Result(ResponseBody::ThreadInterruptRequested)
        );
    }
    // The Turn hasn't ended yet: the Harness says when it has.
    assert_eq!(list(&client)[0].state, ThreadState::Working);
    assert_eq!(logged(&home, &thread_id).len(), 1);
    let instead = RequestBody::thread_interrupt_and_send(thread_id, "Goodbye");
    result(&client, instead);
    assert_eq!(
        received(&home, 4),
        ["Hello", "interrupt", "interrupt", "Goodbye"]
    );
}

#[test]
fn only_a_working_thread_can_be_interrupted() {
    let home = Home::new();
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread_id = create(&client, None).id;
    assert_eq!(
        refusal(&client, interrupt_request(&thread_id)),
        ErrorCode::ThreadNotWorking
    );
    let nowhere = ThreadId::new("01HF7YAT00NOSUCHTHREAD0000");
    assert_eq!(
        refusal(&client, interrupt_request(&nowhere)),
        ErrorCode::UnknownThread
    );
    // Left behind, it would interrupt the Thread's next Turn.
    send(&client, &thread_id, "Hello");
    assert_eq!(received(&home, 1), ["Hello"]);
}

/// A home's database, as a Steady that knew only the first `migrations` left it.
fn open_before(home: &Home, migrations: usize) -> Database {
    let paths = home.paths();
    paths.prepare().unwrap();
    Database::open(
        &paths.database(),
        &paths.progress_note(),
        &MIGRATIONS[..migrations],
        Timestamp::from_unix_millis(0).unwrap(),
        |_| (),
    )
    .unwrap()
}

#[test]
fn a_database_from_before_threads_gains_them() {
    let home = Home::new();
    drop(open_before(&home, 1));
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = create(&client, None);
    send(&client, &thread.id, "Hello");
    assert_eq!(list(&client).len(), 1);
}

#[test]
fn a_message_from_before_steady_ran_harnesses_is_sent_once_it_does() {
    let home = Home::new();
    let item_id = ItemId::new("01HF7YAT00OLDMESSAGE000000");
    let thread_id = ThreadId::new("01HF7YAT00OLDTHREAD0000000");
    let old = Command::prompt_text(CommandId::new("01HF7YAT00OLDCOMMAND000000"), "Old");
    let statement = format!(
        r#"INSERT INTO threads (id, cwd, state, profile)
           VALUES ('{thread_id}', '/', '"working"', 'claude');
           INSERT INTO outbox (command_id, thread_id, body, item_id)
           VALUES ('{}', '{thread_id}', '{}', '{item_id}');"#,
        old.id,
        serde_json::to_string(&old.body).unwrap(),
    );
    open_before(&home, 2)
        .write(move |tx| tx.execute_batch(&statement))
        .unwrap();

    let _steady = home.start(options(&home));
    assert_eq!(received(&home, 1), ["Old"]);
    let (client, _) = home.connect();
    result(&client, interrupt_request(&thread_id));
    assert_eq!(received(&home, 2), ["Old", "interrupt"]);
}

/// The body of a Thread log entry that creates an item with these kind-specific fields.
fn created(id: &str, mut item: Value) -> Value {
    item["id"] = json!(id);
    item["session_index"] = json!(0);
    item["origin"] = json!("live");
    json!({ "type": "create", "item": item })
}

fn user_message(id: &str) -> Value {
    created(
        id,
        json!({ "type": "user_message", "text": id, "attachments": [] }),
    )
}

fn turn_started(id: &str) -> Value {
    created(id, json!({ "type": "turn_started" }))
}

fn turn_finished(id: &str) -> Value {
    let outcome = json!({ "type": "failed" });
    created(id, json!({ "type": "turn_finished", "outcome": outcome }))
}

fn anchored(id: &str) -> Value {
    let patch = json!({ "type": "set_anchor", "anchor": id });
    json!({ "type": "patch", "item_id": id, "patch": patch })
}

/// The entry at `seq`, recorded that many seconds into a minute.
fn old_entry(seq: u64, turn_id: Option<&str>, body: &Value) -> Entry {
    entry_recorded_at(seq, seq, turn_id, body)
}

fn entry_recorded_at(second: u64, seq: u64, turn_id: Option<&str>, body: &Value) -> Entry {
    let timestamp = format!("2026-12-22T00:00:{second:02}.000Z");
    let entry = json!({ "seq": seq, "timestamp": timestamp, "turn_id": turn_id, "body": body });
    serde_json::from_value(entry).unwrap()
}

/// Every entry of a Thread's log, as a client that resumes from its start is sent them.
fn entries(home: &Home, thread_id: &ThreadId) -> Vec<Entry> {
    let (client, _) = home.connect();
    client.subscribe_thread_log(thread_id.clone(), None);
    let head = loop {
        if let ClientEvent::ThreadLogSnapshot { cursor, .. } = next_event(&client) {
            break cursor;
        }
    };
    let (client, _) = home.connect();
    let start = Cursor { seq: 0, ..head };
    client.subscribe_thread_log(thread_id.clone(), Some(start));
    let mut entries = Vec::new();
    while entries.len() < usize::try_from(head.seq).unwrap() {
        match next_event(&client) {
            ClientEvent::ThreadLogEntry { entry, .. } => entries.push(*entry),
            ClientEvent::Subscribed { .. } => {}
            other => panic!("not an entry: {other:?}"),
        }
    }
    entries
}

#[test]
fn a_message_from_before_the_log_named_its_turn_gains_it() {
    let home = Home::new();
    let mut subagents = user_message("subagents");
    subagents["item"]["scope"] = json!("helper");
    let busy = [
        (None, user_message("echoed")),
        (Some("t1"), turn_started("t1-started")),
        (Some("t1"), anchored("echoed")),
        (None, user_message("steers")),
        (None, user_message("queued")),
        (Some("t1"), anchored("steers")),
        (Some("t1"), user_message("not-steadys")),
        (None, subagents),
        (Some("t1"), turn_finished("t1-finished")),
        // Echoed between Turns.
        (None, anchored("queued")),
        (Some("t2"), turn_started("t2-started")),
        (None, user_message("given-up-on")),
        (None, user_message("accepted")),
        (Some("t2"), turn_finished("t2-finished")),
        (Some("t3"), turn_started("t3-started")),
        (Some("t3"), turn_finished("t3-finished")),
        (None, user_message("without-a-turn")),
    ];
    let quiet = [
        (None, user_message("other")),
        (Some("t4"), turn_started("t4-started")),
        (Some("t4"), turn_finished("t4-finished")),
    ];
    let [busy, quiet, empty] =
        [("busy", &busy[..]), ("quiet", &quiet), ("empty", &[])].map(|(thread_id, log)| {
            let log: Vec<Entry> = (1..)
                .zip(log)
                .map(|(seq, (turn_id, body))| old_entry(seq, *turn_id, body))
                .collect();
            (ThreadId::new(thread_id), log)
        });

    let mut old = String::new();
    for (thread_id, log) in [&busy, &quiet, &empty] {
        old += &format!(
            r#"INSERT INTO threads (id, cwd, state, profile)
               VALUES ('{thread_id}', '/', '"idle"', 'claude');"#
        );
        for entry in log {
            let json = serde_json::to_string(entry).unwrap();
            old += &format!(
                "INSERT INTO thread_log VALUES ('{thread_id}', {}, '{json}');",
                entry.seq
            );
        }
    }
    old += r#"INSERT INTO harness_sessions (thread_id, session_index, mapping_state) VALUES
              ('busy', 0, '{"accepted":{"command":"accepted"}}'),
              ('quiet', 0, '{}'),
              ('empty', 0, '{"accepted":{}}');"#;
    open_before(&home, 3)
        .write(move |tx| tx.execute_batch(&old))
        .unwrap();

    let _steady = home.start(options(&home));
    // An added entry has the timestamp of the message it is for.
    let set_turn = |seq: u64, item_id: &str, second: u64, turn_id: &str| {
        let patch = json!({ "type": "set_turn", "turn_id": turn_id });
        let body = json!({ "type": "patch", "item_id": item_id, "patch": patch });
        entry_recorded_at(second, seq, Some(turn_id), &body)
    };
    let added = [
        set_turn(18, "echoed", 1, "t1"),
        set_turn(19, "steers", 4, "t1"),
        set_turn(20, "queued", 5, "t2"),
        set_turn(21, "given-up-on", 12, "t3"),
    ];
    assert_eq!(entries(&home, &busy.0), [&busy.1[..], &added].concat());
    let added = [set_turn(4, "other", 1, "t4")];
    assert_eq!(entries(&home, &quiet.0), [&quiet.1[..], &added].concat());
    assert_eq!(entries(&home, &empty.0), []);
}

#[test]
fn threads_from_before_the_context_usage_column_gain_what_their_logs_say() {
    let home = Home::new();
    let usage = |id: &str, used: u64, window: Option<u64>| {
        let mut item = json!({ "type": "context_usage", "used_tokens": used });
        if let Some(window) = window {
            item["window_tokens"] = json!(window);
        }
        created(id, item)
    };
    let patch = |id: &str, patch: Value| json!({ "type": "patch", "item_id": id, "patch": patch });
    let report = |id: &str, used: u64, window: u64| {
        let report = json!({
            "type": "set_context_usage", "used_tokens": used, "window_tokens": window,
        });
        patch(id, report)
    };
    let rewound = |id: &str| patch(id, json!({ "type": "mark_rewound", "rewind_id": "r1" }));
    let mut subagents = usage("subagents", 7, Some(10));
    subagents["item"]["scope"] = json!("helper");
    let logs = [
        (
            "patched",
            vec![
                usage("old", 1, Some(100)),
                usage("new", 2, None),
                subagents.clone(),
                report("new", 3, 200),
                report("new", 4, 200),
                report("subagents", 8, 10),
            ],
            json!({ "used_tokens": 4, "window_tokens": 200 }),
        ),
        (
            "rewound",
            vec![
                usage("kept", 5, None),
                usage("gone", 6, Some(100)),
                report("gone", 9, 100),
                rewound("gone"),
            ],
            json!({ "used_tokens": 5 }),
        ),
        ("subagents-only", vec![subagents], Value::Null),
        ("empty", vec![], Value::Null),
    ];
    let mut old = String::new();
    for (thread_id, log, _) in &logs {
        old += &format!(
            r#"INSERT INTO threads (id, cwd, state, profile)
               VALUES ('{thread_id}', '/', '"idle"', 'claude');
               INSERT INTO harness_sessions (thread_id, session_index, mapping_state)
               VALUES ('{thread_id}', 0, '{{}}');"#
        );
        for (seq, body) in (1..).zip(log) {
            let json = serde_json::to_string(&old_entry(seq, None, body)).unwrap();
            old += &format!("INSERT INTO thread_log VALUES ('{thread_id}', {seq}, '{json}');");
        }
    }
    open_before(&home, 38)
        .write(move |tx| tx.execute_batch(&old))
        .unwrap();

    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let index = client.subscribe_environment_index();
    let records = wait_for("the Environment index", || {
        while client.events().try_recv().is_ok() {}
        let (cursor, records) = client.environment_index(index)?;
        cursor.map(|_| records)
    });
    for (thread_id, _, expected) in &logs {
        let record = records.get(THREAD_RECORD_KIND, thread_id).unwrap();
        assert_eq!(record["context_usage"], *expected, "{thread_id}");
    }
}
