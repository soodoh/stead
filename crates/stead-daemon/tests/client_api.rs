//! `stead-client` against a real Steady: the handshake, requests, dedupe and Thread logs
//! over the Unix socket, backed by the database.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use common::{Home, Say, build, create_thread, next_event, outcome, said, say, thread_id};
use stead_client::{Client, ClientConfig, ClientEvent};
use stead_daemon::database::thread_log::{self, NewEntry};
use stead_daemon::database::{MIGRATIONS, WriteTx, threads};
use stead_daemon::mapper::{MappingState, map_event};
use stead_daemon::profile::Profiles;
use stead_daemon::serve::{self, Options};
use stead_daemon::session::{Requests, SteadyRequests};
use stead_harness::{Event, EventKind, MessageId, TurnOutcome};
use stead_protocol::codec::{Frame, MAX_FRAME_LEN, length_prefixed};
use stead_protocol::handshake::{Build, ClientKind, RejectReason, Upgrade};
use stead_protocol::request::{ErrorCode, Outcome, Page, RequestBody, ResponseBody, ViewedObject};
use stead_protocol::server::Principal;
use stead_protocol::stream::{Cursor, SubscriptionId};
use stead_protocol::terminal::{TerminalId, TerminalSize};
use stead_protocol::thread_log::limit::CUT_MARKER;
use stead_protocol::thread_log::{
    EntryBody, Item, ItemId, ItemKind, Items, Origin, Patch, ThreadId, Todo, TodoStatus,
};
use stead_protocol::{ControlFrame, Timestamp, Ulid, UuidV7};

/// Asserts that `event` delivers the entry at `cursor` to `subscription_id`.
#[track_caller]
fn assert_entry(event: ClientEvent, subscription_id: SubscriptionId, cursor: Cursor) {
    let ClientEvent::ThreadLogEntry {
        subscription_id: to,
        cursor: at,
        entry,
    } = event
    else {
        panic!("not an entry: {event:?}");
    };
    assert_eq!((to, at, entry.seq), (subscription_id, cursor, cursor.seq));
}

/// The user messages in `items`.
fn messages<'a>(items: &'a Items) -> Vec<&'a str> {
    let text = |kind: &'a ItemKind| match kind {
        ItemKind::UserMessage { text, .. } => text.as_str(),
        other => panic!("not a user message: {other:?}"),
    };
    items
        .as_slice()
        .iter()
        .map(|item| text(&item.kind))
        .collect()
}

/// Like [`say`], under a `client_request_id` the test chose.
fn say_as(client: &Client, client_request_id: UuidV7) -> u64 {
    let request =
        client.request_with_client_request_id(RequestBody::TestIncrement, Some(client_request_id));
    said(outcome(client, request))
}

fn client_request_id() -> UuidV7 {
    "017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap()
}

/// How a Steady `newer` schema versions ahead of this one runs.
fn newer_options(home: &Home, newer: usize) -> Options {
    let later = [
        "CREATE TABLE later_1 (x)",
        "CREATE TABLE later_2 (x)",
        "CREATE TABLE later_3 (x)",
        "CREATE TABLE later_4 (x)",
        "CREATE TABLE later_5 (x)",
    ];
    Options {
        migrations: [MIGRATIONS, &later[..newer]].concat(),
        ..home.options()
    }
}

/// The message of the error Steady fails to start with.
fn start_error(home: &Home, options: Options) -> String {
    let lock = serve::acquire(&home.paths()).unwrap();
    match serve::start_in_process(&home.paths(), lock, options) {
        Ok(_) => panic!("Steady started"),
        Err(error) => error.to_string(),
    }
}

/// The schema versions that backups are kept of.
fn backed_up_versions(home: &Home) -> Vec<usize> {
    let mut versions: Vec<usize> = fs::read_dir(home.paths().data)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let version = name.strip_prefix("steady.db.bak-")?;
            Some(version.parse().expect("a backup is named for its version"))
        })
        .collect();
    versions.sort_unstable();
    versions
}

fn backup(home: &Home, version: usize) -> PathBuf {
    home.paths().data.join(format!("steady.db.bak-{version}"))
}

/// Resumes the Thread's log from `cursor` and returns the snapshot Steady sends instead,
/// because its epoch has changed.
fn snapshot_instead_of_resuming(client: &Client, cursor: Cursor) -> Items {
    client.subscribe_thread_log(thread_id(), Some(cursor));
    assert!(matches!(next_event(client), ClientEvent::Subscribed { .. }));
    let ClientEvent::ThreadLogSnapshot {
        cursor: snapshot,
        items,
        ..
    } = next_event(client)
    else {
        panic!("the subscription starts with a snapshot");
    };
    assert_ne!(snapshot.epoch, cursor.epoch);
    items
}

/// The next snapshot `client` gets, skipping the events before it.
fn next_snapshot(client: &Client) -> (Cursor, Items) {
    loop {
        if let ClientEvent::ThreadLogSnapshot { cursor, items, .. } = next_event(client) {
            return (cursor, items);
        }
    }
}

/// The page of older items that `client` gets next, and whether there are items before it.
fn next_page(client: &Client) -> (Items, bool) {
    let event = next_event(client);
    let ClientEvent::ThreadLogPage {
        items, has_older, ..
    } = event
    else {
        panic!("not a page: {event:?}");
    };
    (items, has_older)
}

/// Subscribes to the Thread's log from its start, and waits for the snapshot.
fn subscribe(client: &Client) -> (SubscriptionId, Cursor) {
    let subscription = client.subscribe_thread_log(thread_id(), None);
    let (cursor, _) = next_snapshot(client);
    (subscription, cursor)
}

#[test]
fn a_client_completes_the_local_handshake_and_pings() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let ping = client.request(RequestBody::Ping);
    assert_eq!(outcome(&client, ping), Outcome::Result(ResponseBody::Pong));
}

#[test]
fn a_client_of_another_build_is_refused_and_told_which_side_to_upgrade() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let same_version = Build {
        git_sha: "0".repeat(40),
        ..build()
    };
    let of = |version: &str| Build {
        version: version.to_owned(),
        ..same_version.clone()
    };
    for (client, upgrade) in [
        (of("0.0.9"), Upgrade::Client),
        (same_version.clone(), Upgrade::Either),
        // This test has no `steady` next to it for Steady to upgrade into.
        (of("0.2.0"), Upgrade::Server),
    ] {
        let config = ClientConfig::local(client, ClientKind::Stead);
        let client = Client::connect_unix(config, home.paths().socket());
        assert_eq!(
            next_event(&client),
            ClientEvent::Rejected {
                reason: RejectReason::BuildMismatch {
                    server_build: build(),
                    upgrade,
                },
            }
        );
    }
}

#[test]
fn a_connection_that_breaks_the_protocol_is_closed_with_a_reason() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let mut stream = UnixStream::connect(home.paths().socket()).unwrap();
    // A frame of length 0 has no kind.
    stream.write_all(&[0; 4]).unwrap();
    let mut received = Vec::new();
    stream.read_to_end(&mut received).unwrap();
    let mut decoder = length_prefixed::Decoder::new();
    decoder.push(&received);
    assert!(matches!(
        decoder.next_frame(),
        Ok(Some(Frame::Control(ControlFrame::ServerHello(_))))
    ));
    assert!(matches!(
        decoder.next_frame(),
        Ok(Some(Frame::Control(ControlFrame::ProtocolError { .. })))
    ));
}

#[test]
fn the_environment_id_survives_a_restart() {
    let home = Home::new();
    let steady = home.start(home.options());
    let (client, first) = home.connect();
    drop(client);
    drop(steady);
    let _steady = home.start(home.options());
    let (_client, second) = home.connect();
    assert_eq!(first, second);
}

#[test]
fn a_subscription_starts_with_a_snapshot_then_gets_live_entries() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let (writer, _) = home.connect();
    say(&writer);
    say(&writer);

    let (viewer, _) = home.connect();
    let subscription_id = viewer.subscribe_thread_log(thread_id(), None);
    let (snapshot, items) = next_snapshot(&viewer);
    assert_eq!(snapshot.seq, 2);
    assert_eq!(messages(&items), ["message 1", "message 2"]);

    say(&writer);
    let live = Cursor { seq: 3, ..snapshot };
    assert_entry(next_event(&viewer), subscription_id, live);
    let (cursor, items) = viewer.thread_log(subscription_id).unwrap();
    assert_eq!(cursor, Some(live));
    assert_eq!(messages(&items), ["message 1", "message 2", "message 3"]);
}

#[test]
fn a_tail_window_opens_at_the_latest_items_and_loads_older_ones() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let (writer, _) = home.connect();
    for _ in 0..6 {
        say(&writer);
    }

    let (viewer, _) = home.connect();
    let subscription_id = viewer.subscribe_thread_log_tail(thread_id(), 2);
    let (snapshot, items) = next_snapshot(&viewer);
    assert_eq!(snapshot.seq, 6);
    assert_eq!(messages(&items), ["message 5", "message 6"]);

    say(&writer);
    let live = Cursor { seq: 7, ..snapshot };
    assert_entry(next_event(&viewer), subscription_id, live);

    let load_older = |limit| {
        viewer.load_older(subscription_id, limit);
        next_page(&viewer)
    };
    let (page, has_older) = load_older(3);
    assert_eq!(messages(&page), ["message 2", "message 3", "message 4"]);
    assert!(has_older);
    let (page, has_older) = load_older(3);
    assert_eq!(messages(&page), ["message 1"]);
    assert!(!has_older);

    let (cursor, items) = viewer.thread_log(subscription_id).unwrap();
    assert_eq!(cursor, Some(live));
    let every_message: Vec<String> = (1..=7).map(|n| format!("message {n}")).collect();
    assert_eq!(messages(&items), every_message);
}

#[test]
fn a_subscription_resumes_after_steady_restarts_without_a_snapshot() {
    let home = Home::new();
    let steady = home.start(home.options());
    let (viewer, _) = home.connect();
    say(&viewer);
    let (subscription_id, snapshot) = subscribe(&viewer);
    drop(steady);
    assert_eq!(next_event(&viewer), ClientEvent::Disconnected);

    let _steady = home.start(home.options());
    assert!(matches!(next_event(&viewer), ClientEvent::Connected { .. }));
    assert_eq!(
        next_event(&viewer),
        ClientEvent::Subscribed { subscription_id }
    );
    let (writer, _) = home.connect();
    say(&writer);
    // The next event is the new entry, in the same epoch: the log wasn't sent again.
    assert_entry(
        next_event(&viewer),
        subscription_id,
        Cursor { seq: 2, ..snapshot },
    );
}

#[test]
fn a_long_log_resumes_with_every_entry_after_the_cursor() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let (writer, _) = home.connect();
    for _ in 0..600 {
        say(&writer);
    }
    let (_, head) = subscribe(&writer);

    let (viewer, _) = home.connect();
    let from = Cursor { seq: 10, ..head };
    viewer.subscribe_thread_log(thread_id(), Some(from));
    assert!(matches!(
        next_event(&viewer),
        ClientEvent::Subscribed { .. }
    ));
    for seq in 11..=600 {
        let ClientEvent::ThreadLogEntry { cursor, .. } = next_event(&viewer) else {
            panic!("the subscription resumes with entries only");
        };
        assert_eq!(cursor, Cursor { seq, ..head });
    }
}

/// How a Steady runs whose message `seq` is too long for one frame.
fn oversized_options(home: &Home, seq: u64) -> Options {
    Options {
        requests: Arc::new(Say {
            oversized: Some(seq),
            ..Say::default()
        }),
        ..home.options()
    }
}

/// Asserts that `text` starts as the oversized message does and says that it was cut short.
#[track_caller]
fn assert_cut_short(text: &str) {
    assert!(text.starts_with("xxxx"));
    assert!(text.ends_with(CUT_MARKER), "it isn't marked as cut");
    assert!(text.len() < MAX_FRAME_LEN);
}

#[test]
fn a_thread_with_an_item_too_large_to_send_opens_with_the_item_cut_short() {
    let home = Home::new();
    let _steady = home.start(oversized_options(&home, 1));
    let (writer, _) = home.connect();
    say(&writer);
    let (viewer, _) = home.connect();
    let subscription_id = viewer.subscribe_thread_log(thread_id(), None);
    assert_eq!(
        next_event(&viewer),
        ClientEvent::Subscribed { subscription_id }
    );
    let ClientEvent::ThreadLogSnapshot { cursor, items, .. } = next_event(&viewer) else {
        panic!("the snapshot arrives");
    };
    assert_eq!(cursor.seq, 1);
    assert_cut_short(messages(&items)[0]);
    say(&writer);
    assert_entry(
        next_event(&viewer),
        subscription_id,
        Cursor { seq: 2, ..cursor },
    );
}

#[test]
fn a_live_entry_too_large_to_send_arrives_cut_short_and_interrupts_no_subscription() {
    let home = Home::new();
    let _steady = home.start(oversized_options(&home, 2));
    let (writer, _) = home.connect();
    say(&writer);
    let (viewer, _) = home.connect();
    let (first, cursor) = subscribe(&viewer);
    let (second, _) = subscribe(&viewer);
    say(&writer);
    say(&writer);
    let mut next = BTreeMap::from([(first, 2), (second, 2)]);
    for _ in 0..4 {
        let event = next_event(&viewer);
        let ClientEvent::ThreadLogEntry {
            subscription_id, ..
        } = event
        else {
            panic!("not an entry: {event:?}");
        };
        let seq = next.get_mut(&subscription_id).unwrap();
        assert_entry(
            event,
            subscription_id,
            Cursor {
                seq: *seq,
                ..cursor
            },
        );
        *seq += 1;
    }
    for subscription_id in [first, second] {
        let (_, items) = viewer.thread_log(subscription_id).unwrap();
        let messages = messages(&items);
        assert_eq!((messages[0], messages[2]), ("message 1", "message 3"));
        assert_cut_short(messages[1]);
    }
}

#[test]
fn a_resume_from_before_an_entry_too_large_to_send_gets_every_entry() {
    let home = Home::new();
    let _steady = home.start(oversized_options(&home, 2));
    let (writer, _) = home.connect();
    say(&writer);
    let (_, cursor) = subscribe(&writer);
    say(&writer);
    say(&writer);

    let (viewer, _) = home.connect();
    let subscription_id = viewer.subscribe_thread_log(thread_id(), Some(cursor));
    assert_eq!(
        next_event(&viewer),
        ClientEvent::Subscribed { subscription_id }
    );
    for seq in [2, 3] {
        assert_entry(
            next_event(&viewer),
            subscription_id,
            Cursor { seq, ..cursor },
        );
    }
    let (_, items) = viewer.thread_log(subscription_id).unwrap();
    assert_cut_short(messages(&items)[0]);
}

#[test]
fn an_item_too_large_to_send_can_be_paged_back_to_and_past() {
    let home = Home::new();
    let _steady = home.start(oversized_options(&home, 2));
    let (writer, _) = home.connect();
    for _ in 0..3 {
        say(&writer);
    }
    let (viewer, _) = home.connect();
    let subscription_id = viewer.subscribe_thread_log_tail(thread_id(), 1);
    let (_, items) = next_snapshot(&viewer);
    assert_eq!(messages(&items), ["message 3"]);

    viewer.load_older(subscription_id, 10);
    let (page, has_older) = next_page(&viewer);
    assert_eq!(page.len(), 1);
    assert_cut_short(messages(&page)[0]);
    assert!(has_older);

    viewer.load_older(subscription_id, 10);
    let (page, has_older) = next_page(&viewer);
    assert_eq!(messages(&page), ["message 1"]);
    assert!(!has_older);
}

/// [`Say`], and the requests Steady answers itself.
#[derive(Default)]
struct SayAndSteady(Say);

impl Requests for SayAndSteady {
    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        principal: Principal,
        body: RequestBody,
        profiles: &Profiles,
        repo: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        match body {
            RequestBody::TestIncrement => self.0.apply(tx, principal, body, profiles, repo, now),
            _ => SteadyRequests.apply(tx, principal, body, profiles, repo, now),
        }
    }
}

#[test]
fn a_read_watermark_moves_only_on_and_never_past_the_log() {
    let home = Home::new();
    let options = Options {
        requests: Arc::new(SayAndSteady::default()),
        ..home.options()
    };
    let steady = home.start(options);
    let (client, _) = home.connect();
    say(&client);
    say(&client);
    let thread_id = thread_id();
    let mark = |seq| {
        let request = client.request(RequestBody::ThreadMarkRead {
            thread_id: thread_id.clone(),
            seq,
        });
        outcome(&client, request)
    };
    let marked = Outcome::Result(ResponseBody::ThreadMarkedRead);
    let watermark = || {
        let database = rusqlite::Connection::open(home.paths().database()).unwrap();
        threads::read_watermark(&database, &thread_id).unwrap()
    };

    assert_eq!(watermark(), Some(0));
    assert_eq!(mark(1), marked);
    assert_eq!(watermark(), Some(1));
    // Another Device may be behind.
    assert_eq!(mark(2), marked);
    assert_eq!(mark(1), marked);
    assert_eq!(watermark(), Some(2));
    // Past the end of the log would keep what comes next read before it is there.
    assert_eq!(mark(9), marked);
    assert_eq!(watermark(), Some(2));
    drop(steady);
}

#[test]
fn a_read_watermark_of_a_thread_steady_lacks_is_refused() {
    let home = Home::new();
    let options = Options {
        requests: Arc::new(SayAndSteady::default()),
        ..home.options()
    };
    let _steady = home.start(options);
    let (client, _) = home.connect();
    let request = client.request(RequestBody::ThreadMarkRead {
        thread_id: ThreadId::new("01KCRT00000000000000000009"),
        seq: 1,
    });
    let Outcome::Error(error) = outcome(&client, request) else {
        panic!("a Thread that isn't there was marked");
    };
    assert_eq!(error.code, ErrorCode::UnknownThread);
}

#[test]
fn a_view_of_a_page_is_noted() {
    let home = Home::new();
    let _steady = home.start(Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    });
    let (client, _) = home.connect();
    for object in [
        ViewedObject::Page { page: Page::Usage },
        ViewedObject::Unsupported,
    ] {
        let request = client.request(RequestBody::ViewActivity {
            object,
            focused: true,
            last_input: Timestamp::from_unix_millis(0).unwrap(),
        });
        let noted = Outcome::Result(ResponseBody::ViewActivityNoted);
        assert_eq!(outcome(&client, request), noted);
    }
}

/// Answers `test_increment` by creating the Thread with these entries in its log, and returns
/// how many there are.
struct WriteEntries(fn() -> Vec<EntryBody>);

impl Requests for WriteEntries {
    fn apply(
        &self,
        tx: &mut WriteTx<'_>,
        _: Principal,
        _: RequestBody,
        _: &Profiles,
        _: Option<&str>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        create_thread(tx)?;
        let mut count = 0;
        for body in (self.0)() {
            let entry = NewEntry {
                timestamp: now,
                turn_id: None,
                body,
            };
            count = thread_log::append(tx, &thread_id(), entry)?.seq;
        }
        Ok(Outcome::Result(ResponseBody::TestIncremented { count }))
    }
}

/// What the mapper writes for a message that streams in as many small pieces, which are too
/// long for one frame together, and the end of its Turn.
fn long_streamed_message() -> Vec<EntryBody> {
    let message_id = MessageId::new("message");
    let started = EventKind::AssistantMessageStarted {
        message_id: message_id.clone(),
    };
    let delta = EventKind::AssistantTextDelta {
        message_id: message_id.clone(),
        delta: "x".repeat(64 * 1024),
    };
    let ended = [
        EventKind::AssistantMessageFinished { message_id },
        EventKind::TurnFinished {
            outcome: TurnOutcome::Completed,
        },
    ];
    let mut state = MappingState::new(0);
    let mut ids = 0;
    let mut bodies = Vec::new();
    for event in [vec![started], vec![delta; 300], ended.to_vec()].concat() {
        let mapped = map_event(state, &Event::new(event), || {
            ids += 1;
            Ulid::from_u128(ids)
        });
        state = mapped.state;
        bodies.extend(mapped.entries.into_iter().map(|entry| entry.body));
    }
    bodies
}

/// A todo list, and a patch that makes it too long for one frame though no todo is long.
fn long_todo_list() -> Vec<EntryBody> {
    let item_id = ItemId::new("todos");
    let todo = Todo {
        text: "x".repeat(900),
        status: TodoStatus::Pending,
    };
    let item = Item {
        id: item_id.clone(),
        turn_id: None,
        scope: None,
        session_index: 0,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind: ItemKind::TodoList { todos: Vec::new() },
    };
    let patch = Patch::SetTodos {
        todos: vec![todo; 20_000],
    };
    vec![
        EntryBody::Create { item },
        EntryBody::Patch { item_id, patch },
    ]
}

#[test]
fn a_message_streamed_past_the_limit_opens_and_can_be_paged_back_to() {
    let home = Home::new();
    let _steady = home.start(Options {
        requests: Arc::new(WriteEntries(long_streamed_message)),
        ..home.options()
    });
    let (writer, _) = home.connect();
    say(&writer);

    let assert_message_cut_short = |items: &Items| {
        let ItemKind::AssistantMessage { text } = &items.as_slice()[0].kind else {
            panic!("the message comes first");
        };
        assert_cut_short(text);
    };
    let (viewer, _) = home.connect();
    viewer.subscribe_thread_log(thread_id(), None);
    let (_, items) = next_snapshot(&viewer);
    assert_eq!(items.len(), 2);
    assert_message_cut_short(&items);

    let (viewer, _) = home.connect();
    let tail = viewer.subscribe_thread_log_tail(thread_id(), 1);
    assert_eq!(next_snapshot(&viewer).1.len(), 1);
    viewer.load_older(tail, 10);
    let (page, has_older) = next_page(&viewer);
    assert_message_cut_short(&page);
    assert!(!has_older);
}

#[test]
fn what_no_cut_makes_fit_arrives_as_a_placeholder_in_a_snapshot_and_on_resume() {
    let home = Home::new();
    let _steady = home.start(Options {
        requests: Arc::new(WriteEntries(long_todo_list)),
        ..home.options()
    });
    let (writer, _) = home.connect();
    say(&writer);
    let placeholders = |items: &Items| -> Vec<String> {
        let kinds = items.as_slice().iter().map(|item| &item.kind);
        kinds
            .filter_map(|kind| match kind {
                ItemKind::Unknown { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect()
    };

    let (viewer, _) = home.connect();
    viewer.subscribe_thread_log(thread_id(), None);
    let (head, items) = next_snapshot(&viewer);
    assert_eq!(head.seq, 2);
    assert_eq!(placeholders(&items), ["todo_list"]);

    let start = Cursor { seq: 0, ..head };
    let subscription_id = viewer.subscribe_thread_log(thread_id(), Some(start));
    assert_eq!(
        next_event(&viewer),
        ClientEvent::Subscribed { subscription_id }
    );
    for seq in [1, 2] {
        assert_entry(next_event(&viewer), subscription_id, Cursor { seq, ..head });
    }
    let (_, items) = viewer.thread_log(subscription_id).unwrap();
    assert_eq!(placeholders(&items), ["set_todos"]);
}

#[test]
fn subscribing_to_a_thread_steady_lacks_fails() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    client.subscribe_thread_log(ThreadId::new("01HF7YAT00NOSUCHTHREAD0000"), None);
    let ClientEvent::SubscribeFailed { error, .. } = next_event(&client) else {
        panic!("the subscription fails");
    };
    assert_eq!(error.code, ErrorCode::UnknownThread);
}

#[test]
fn attaching_to_a_terminal_steady_lacks_fails() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let terminal_id = TerminalId::new("01HF7YAT00NOSUCHTERM000000");
    client.attach_terminal(terminal_id, TerminalSize::new(80, 24).unwrap());
    let ClientEvent::SubscribeFailed { error, .. } = next_event(&client) else {
        panic!("the attach fails");
    };
    assert_eq!(error.code, ErrorCode::UnknownTerminal);
}

#[test]
fn a_repeated_request_gets_the_stored_response_for_24_hours() {
    let home = Home::new();
    let steady = home.start(home.options());
    let (client, _) = home.connect();
    assert_eq!(say_as(&client, client_request_id()), 1);
    assert_eq!(say(&client), 2);
    drop(client);
    drop(steady);

    home.advance_clock(Duration::from_secs(24 * 60 * 60 - 1));
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    assert_eq!(say_as(&client, client_request_id()), 1);
    client.subscribe_thread_log(thread_id(), None);
    let (_, items) = next_snapshot(&client);
    assert_eq!(messages(&items), ["message 1", "message 2"]);

    home.advance_clock(Duration::from_secs(1));
    assert_eq!(say_as(&client, client_request_id()), 3);
    assert_eq!(say_as(&client, client_request_id()), 3);
}

#[test]
fn a_request_racing_its_own_repeat_applies_once() {
    let home = Home::new();
    let _steady = home.start(home.options());
    let clients: Vec<Client> = (0..8).map(|_| home.connect().0).collect();
    let requests: Vec<_> = clients
        .iter()
        .map(|client| {
            client.request_with_client_request_id(
                RequestBody::TestIncrement,
                Some(client_request_id()),
            )
        })
        .collect();
    for (client, request) in clients.iter().zip(requests) {
        assert_eq!(said(outcome(client, request)), 1);
    }
    assert_eq!(say(&clients[0]), 2);
}

#[test]
fn a_request_the_database_fails_leaves_nothing_behind_and_is_sent_again() {
    let home = Home::new();
    let _steady = home.start(Options {
        requests: Arc::new(Say {
            failures: AtomicUsize::new(1),
            ..Say::default()
        }),
        ..home.options()
    });
    let (client, _) = home.connect();
    let request = client.request(RequestBody::TestIncrement);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    // The first try's message was rolled back, so this one is the first again.
    assert_eq!(said(outcome(&client, request)), 1);
}

#[test]
fn the_database_is_a_private_file_in_wal_mode() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let _steady = home.start(home.options());
    let data = home.paths().data;
    for file in ["steady.db", "steady.db-wal"] {
        let mode = fs::metadata(data.join(file)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{file}");
    }
}

#[test]
fn migrating_backs_the_database_up_first_and_keeps_its_content() {
    let home = Home::new();
    let version = MIGRATIONS.len();
    let steady = home.start(home.options());
    let (client, _) = home.connect();
    say(&client);
    drop(steady);
    assert!(
        backed_up_versions(&home).is_empty(),
        "a new database has no backup"
    );

    let steady = home.start(newer_options(&home, 1));
    assert_eq!(backed_up_versions(&home), [version]);
    say(&client);
    let (_, cursor) = subscribe(&client);
    drop(client);
    drop(steady);

    // The backup is the database as the older Steady left it.
    fs::copy(backup(&home, version), home.paths().database()).unwrap();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let items = snapshot_instead_of_resuming(&client, cursor);
    assert_eq!(messages(&items), ["message 1"]);
}

#[test]
fn the_last_three_backups_are_kept() {
    let home = Home::new();
    for newer in 0..=5 {
        drop(home.start(newer_options(&home, newer)));
    }
    let first = MIGRATIONS.len();
    assert_eq!(backed_up_versions(&home), [first + 2, first + 3, first + 4]);
    // Starting without migrating backs nothing up.
    drop(home.start(newer_options(&home, 5)));
    assert_eq!(backed_up_versions(&home), [first + 2, first + 3, first + 4]);
}

#[test]
fn a_migration_that_fails_changes_nothing() {
    let home = Home::new();
    drop(home.start(home.options()));
    let mut options = newer_options(&home, 1);
    options.migrations.push("CREATE TABLE threads (x)");
    let error = start_error(&home, options);
    assert!(error.contains("already exists"), "{error}");
    // Even the migration before it was undone, so the older Steady still starts.
    let _steady = home.start(home.options());
    home.connect();
}

#[test]
fn a_database_from_a_newer_steady_is_refused() {
    let home = Home::new();
    drop(home.start(newer_options(&home, 1)));
    let error = start_error(&home, home.options());
    assert!(error.contains("from a newer Steady"), "{error}");
}

#[test]
fn a_replaced_database_has_a_new_epoch() {
    let home = Home::new();
    let steady = home.start(home.options());
    let (client, _) = home.connect();
    say(&client);
    let (_, cursor) = subscribe(&client);
    drop(client);
    drop(steady);

    fs::remove_file(home.paths().database()).unwrap();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    say(&client);
    snapshot_instead_of_resuming(&client, cursor);
}

#[test]
fn a_database_restored_in_place_has_a_new_epoch() {
    let home = Home::new();
    let database = home.paths().database();
    let copy = database.with_extension("copy");
    let steady = home.start(home.options());
    let (client, _) = home.connect();
    say(&client);
    drop(steady);
    fs::copy(&database, &copy).unwrap();
    let steady = home.start(home.options());
    say(&client);
    let (_, cursor) = subscribe(&client);
    drop(client);
    drop(steady);

    fs::copy(&copy, &database).unwrap();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    // As many entries as before, so only the epoch tells the logs apart.
    say(&client);
    let items = snapshot_instead_of_resuming(&client, cursor);
    assert_eq!(items.len(), 2);
}

/// Copies the database while Steady runs, adds a message, stops Steady, and has `restore`
/// put the copy, its first argument, back at its second.
fn restore_a_copy_made_while_steady_ran(restore: impl Fn(&Path, &Path)) {
    let home = Home::new();
    let data = home.paths().data;
    let steady = home.start(home.options());
    let (client, _) = home.connect();
    say(&client);
    for file in ["steady.db", "steady.db-wal"] {
        fs::copy(data.join(file), data.join(format!("copy-{file}"))).unwrap();
    }
    say(&client);
    let (_, cursor) = subscribe(&client);
    drop(client);
    drop(steady);

    for file in ["steady.db", "steady.db-wal"] {
        restore(&data.join(format!("copy-{file}")), &data.join(file));
    }
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    say(&client);
    let items = snapshot_instead_of_resuming(&client, cursor);
    assert_eq!(items.len(), 2);
}

#[test]
fn a_copy_made_while_steady_ran_has_a_new_epoch_once_moved_back() {
    restore_a_copy_made_while_steady_ran(|copy, file| fs::rename(copy, file).unwrap());
}

#[test]
fn a_copy_made_while_steady_ran_has_a_new_epoch_once_written_back_in_place() {
    restore_a_copy_made_while_steady_ran(|copy, file| {
        fs::copy(copy, file).unwrap();
    });
}

/// Copies the files in `from` to `to`, writing over any already there in place, as
/// `cp -a from/. to/` does.
fn copy_files(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

/// Saves copies of `directories` while Steady is stopped, adds a message, stops Steady, and
/// has `restore` put each copy, its first argument, back at its second.
fn restore_directories(home: &Home, directories: &[PathBuf], restore: impl Fn(&Path, &Path)) {
    let steady = home.start(home.options());
    let (client, _) = home.connect();
    say(&client);
    drop(steady);
    for directory in directories {
        copy_files(directory, &directory.with_extension("saved"));
    }
    let steady = home.start(home.options());
    say(&client);
    let (_, cursor) = subscribe(&client);
    drop(client);
    drop(steady);

    for directory in directories {
        restore(&directory.with_extension("saved"), directory);
    }
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    say(&client);
    let items = snapshot_instead_of_resuming(&client, cursor);
    assert_eq!(items.len(), 2);
}

fn remove_and_copy(saved: &Path, directory: &Path) {
    fs::remove_dir_all(directory).unwrap();
    copy_files(saved, directory);
}

// Written over in place, every file keeps its inode and birth time.
#[test]
fn a_data_directory_written_back_in_place_has_a_new_epoch() {
    let home = Home::new();
    restore_directories(&home, &[home.paths().data], copy_files);
}

#[test]
fn a_data_directory_removed_and_copied_back_has_a_new_epoch() {
    let home = Home::new();
    restore_directories(&home, &[home.paths().data], remove_and_copy);
}

// Everything Steady wrote goes back in time together, so only the files being new ones,
// often with the same inodes, tells.
#[test]
fn data_and_state_directories_removed_and_copied_back_have_a_new_epoch() {
    let home = Home::new();
    let paths = home.paths();
    restore_directories(&home, &[paths.data, paths.state], remove_and_copy);
}

#[test]
fn an_unreadable_progress_note_costs_only_a_new_epoch() {
    let home = Home::new();
    let steady = home.start(home.options());
    let (client, _) = home.connect();
    say(&client);
    let (_, cursor) = subscribe(&client);
    drop(client);
    drop(steady);

    fs::write(home.paths().progress_note(), [0xff; 8]).unwrap();
    let _steady = home.start(home.options());
    let (client, _) = home.connect();
    let items = snapshot_instead_of_resuming(&client, cursor);
    assert_eq!(messages(&items), ["message 1"]);
}
