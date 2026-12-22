//! Threads through `stead-client` against a real Steady: creating, listing, messaging and
//! interrupting them.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::{Home, next_event, outcome};
use stead_client::{Client, ClientEvent};
use stead_daemon::database::outbox::{self, QueuedCommand};
use stead_daemon::database::{Database, MIGRATIONS, WriteTx};
use stead_daemon::serve::Options;
use stead_daemon::session::{Requests, SteadyRequests};
use stead_harness::{CommandBody, ContentBlock};
use stead_protocol::request::{
    ErrorCode, MAX_MESSAGE_LEN, MAX_TITLE_LEN, Outcome, RequestBody, ResponseBody,
};
use stead_protocol::server::Principal;
use stead_protocol::thread::{Thread, ThreadState};
use stead_protocol::thread_log::{Item, ItemId, ItemKind, Origin, ThreadId};
use stead_protocol::{Timestamp, UuidV7};

/// How the tests' Steady runs, answering the requests a released one does.
fn options(home: &Home) -> Options {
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
    }
}

fn create(client: &Client, title: Option<&str>) -> Thread {
    match result(client, create_request("/", title)) {
        ResponseBody::ThreadCreated { thread } => thread,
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
    RequestBody::ThreadSend {
        thread_id: thread_id.clone(),
        text: text.to_owned(),
    }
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
        Outcome::Result(ResponseBody::ThreadSent { item_id }) => item_id,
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

/// The commands waiting for the Thread's Harness, as Steady finds them when it starts. No
/// Steady may be running.
fn queued(home: &Home, thread_id: &ThreadId) -> Vec<QueuedCommand> {
    let paths = home.paths();
    let now = Timestamp::from_unix_millis(0).unwrap();
    let database = Database::open(
        &paths.database(),
        &paths.progress_note(),
        MIGRATIONS,
        now,
        |_| (),
    )
    .unwrap();
    database
        .read(|connection| outbox::commands(connection, thread_id))
        .unwrap()
}

/// The queued form of a message: a prompt with its text, tied to its item.
fn is_prompt(queued: &QueuedCommand, text: &str, item_id: &ItemId) -> bool {
    queued.item_id.as_ref() == Some(item_id)
        && queued.command.body
            == CommandBody::Prompt {
                content: vec![ContentBlock::text(text)],
            }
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
            cwd: "/".to_owned(),
            title: Some("Fix the build".to_owned()),
            state: ThreadState::Idle,
            profile: "claude".to_owned(),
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
    let created: Vec<Thread> = ["first", "second", "third"]
        .into_iter()
        .map(|title| {
            home.advance_clock(Duration::from_millis(1));
            create(&client, Some(title))
        })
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

    // No Harness runs, so only Steady can have written it.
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
    home.advance_clock(Duration::from_millis(1));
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
    let steady = home.start(options(&home));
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
    drop((client, clients));
    drop(steady);

    let queued = queued(&home, &thread_id);
    assert_eq!(queued.len(), 1);
    assert!(is_prompt(&queued[0], "Hello", item_id), "{queued:?}");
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
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let is_send = matches!(body, RequestBody::ThreadSend { .. });
        let outcome = SteadyRequests.apply(tx, principal, body, now)?;
        if is_send && !self.failed.swap(true, Ordering::SeqCst) {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Ok(outcome)
    }
}

#[test]
fn a_message_the_database_fails_leaves_no_half_of_itself_behind() {
    let home = Home::new();
    let steady = home.start(Options {
        requests: Arc::new(FailsOneSend::default()),
        ..home.options()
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
    drop(client);
    drop(steady);
    let queued = queued(&home, &thread_id);
    assert_eq!(queued.len(), 1);
    assert!(is_prompt(&queued[0], "Hello", &item_id), "{queued:?}");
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
}

#[test]
fn an_interrupt_is_queued_behind_the_message_it_interrupts() {
    let home = Home::new();
    let steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread_id = create(&client, None).id;
    let item_id = send(&client, &thread_id, "Hello");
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
    drop(client);
    drop(steady);

    let queued = queued(&home, &thread_id);
    let [prompt, interrupt] = queued.as_slice() else {
        panic!("the message, then one interrupt: {queued:?}");
    };
    assert!(is_prompt(prompt, "Hello", &item_id), "{prompt:?}");
    assert_eq!(interrupt.command.body, CommandBody::Interrupt);
    assert_eq!(interrupt.item_id, None);
    assert_ne!(prompt.command.id, interrupt.command.id);
}

#[test]
fn only_a_working_thread_can_be_interrupted() {
    let home = Home::new();
    let steady = home.start(options(&home));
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
    drop(client);
    drop(steady);
    // Left behind, it would interrupt the Thread's next Turn.
    assert_eq!(queued(&home, &thread_id), []);
}

#[test]
fn a_database_from_before_threads_gains_them() {
    let home = Home::new();
    drop(home.start(Options {
        migrations: MIGRATIONS[..1].to_vec(),
        ..options(&home)
    }));
    let _steady = home.start(options(&home));
    let (client, _) = home.connect();
    let thread = create(&client, None);
    send(&client, &thread.id, "Hello");
    assert_eq!(list(&client).len(), 1);
}
