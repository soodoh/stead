//! The scripted fake Steady, seen through `stead-client` as `stead` sees it.

mod common;

use std::thread;

use common::fake_steady::{ENVIRONMENT_ID, FakeSteady, fixture_thread_log};
use common::{PATIENCE, Scratch};
use serde_json::json;
use stead_cli::build;
use stead_client::{Client, ClientConfig, ClientEvent};
use stead_protocol::handshake::ClientKind;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::stream::Stream;
use stead_protocol::thread_log::{ItemKind, ThreadId};

fn next_event(client: &Client) -> ClientEvent {
    client
        .events()
        .recv_timeout(PATIENCE)
        .expect("the client emits an event")
}

fn connected() -> ClientEvent {
    ClientEvent::Connected {
        environment_id: ENVIRONMENT_ID.parse().unwrap(),
    }
}

/// The outcome of `body`, sent on a client with nothing else going on.
fn ask(client: &Client, body: RequestBody) -> Outcome {
    let request = client.request(body);
    match next_event(client) {
        ClientEvent::Response {
            request_id,
            outcome,
        } if request_id == request => outcome,
        event => panic!("expected the response, got {event:?}"),
    }
}

#[test]
fn a_seeded_thread_log_arrives_as_a_snapshot_then_live_entries() {
    let steady = FakeSteady::new();
    let (thread_id, mut entries) = fixture_thread_log("resume/no_cursor");
    let live = entries.split_off(3);
    steady.append_thread_log(&thread_id, entries);

    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let subscription_id = client.subscribe_thread_log(thread_id.clone(), None);
    assert_eq!(
        next_event(&client),
        ClientEvent::Subscribed { subscription_id }
    );
    let ClientEvent::ThreadLogSnapshot { cursor, items, .. } = next_event(&client) else {
        panic!("the subscription starts with a snapshot");
    };
    assert_eq!(cursor.seq, 3);
    assert_eq!(items.len(), 3);

    steady.append_thread_log(&thread_id, live);
    let ClientEvent::ThreadLogEntry { cursor, .. } = next_event(&client) else {
        panic!("an appended entry arrives live");
    };
    assert_eq!(cursor.seq, 4);
    let (_, items) = client.thread_log(subscription_id).unwrap();
    assert_eq!(
        items.as_slice()[2].kind,
        ItemKind::AssistantMessage {
            text: "I'll run the tests.".to_owned()
        }
    );
}

#[test]
fn a_dropped_client_reconnects_and_resumes_without_missing_or_repeating_entries() {
    let steady = FakeSteady::new();
    let (thread_id, mut entries) = fixture_thread_log("resume/no_cursor");
    let missed = entries.split_off(3);
    steady.append_thread_log(&thread_id, entries);
    let client = steady.client();
    let subscription_id = client.subscribe_thread_log(thread_id.clone(), None);
    while !matches!(next_event(&client), ClientEvent::ThreadLogSnapshot { .. }) {}

    steady.disconnect_clients();
    steady.append_thread_log(&thread_id, missed);

    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    assert_eq!(next_event(&client), connected());
    assert_eq!(
        next_event(&client),
        ClientEvent::Subscribed { subscription_id }
    );
    let ClientEvent::ThreadLogEntry { cursor, .. } = next_event(&client) else {
        panic!("the subscription resumes with the entry it missed");
    };
    assert_eq!(cursor.seq, 4);
}

#[test]
fn canned_responses_answer_in_order_and_anything_else_is_refused() {
    let steady = FakeSteady::new();
    let first = Outcome::Result(ResponseBody::TestIncremented { count: 7 });
    let second = Outcome::Error(RequestError {
        code: ErrorCode::UnknownThread,
        message: "gone".to_owned(),
    });
    steady.respond(RequestBody::TestIncrement, first.clone());
    steady.respond(RequestBody::TestIncrement, second.clone());

    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    assert_eq!(ask(&client, RequestBody::TestIncrement), first);
    assert_eq!(ask(&client, RequestBody::TestIncrement), second);
    let Outcome::Error(error) = ask(&client, RequestBody::TestIncrement) else {
        panic!("a request with no canned response fails");
    };
    assert_eq!(error.code, ErrorCode::UnknownRequest);
}

#[test]
fn a_response_can_be_made_from_the_seeded_index_records() {
    let steady = FakeSteady::new();
    steady.upsert_index_record("thread", "t1", json!({ "title": "First" }));
    steady.upsert_index_record("thread", "t2", json!({ "title": "Second" }));
    steady.upsert_index_record("thread", "t2", json!({ "title": "Renamed" }));
    steady.upsert_index_record("project", "p1", json!({ "name": "stead" }));
    steady.respond_with(|body, index| {
        let RequestBody::TestIncrement = body else {
            return None;
        };
        assert_eq!(
            index.get("thread", "t2"),
            Some(&json!({ "title": "Renamed" }))
        );
        let count = index.of_kind("thread").count() as u64;
        Some(Outcome::Result(ResponseBody::TestIncremented { count }))
    });

    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let counted = Outcome::Result(ResponseBody::TestIncremented { count: 2 });
    assert_eq!(ask(&client, RequestBody::TestIncrement), counted);
}

#[test]
fn seeded_index_records_arrive_as_a_snapshot_then_live_changes() {
    let steady = FakeSteady::new();
    steady.upsert_index_record("thread", "t1", json!({ "title": "First" }));
    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let subscription_id = client.subscribe_environment_index();
    assert_eq!(
        next_event(&client),
        ClientEvent::Subscribed { subscription_id }
    );
    let ClientEvent::EnvironmentIndexSnapshot { records, .. } = next_event(&client) else {
        panic!("the subscription starts with a snapshot");
    };
    assert_eq!(
        records.get("thread", "t1"),
        Some(&json!({ "title": "First" }))
    );

    steady.upsert_index_record("thread", "t2", json!({ "title": "Second" }));
    assert!(matches!(
        next_event(&client),
        ClientEvent::EnvironmentIndexChange { .. }
    ));
    steady.disconnect_clients();
    steady.delete_index_record("thread", "t1");
    while !matches!(
        next_event(&client),
        ClientEvent::EnvironmentIndexChange { .. }
    ) {}

    let (cursor, records) = client.environment_index(subscription_id).unwrap();
    assert_eq!(cursor.unwrap().seq, 3);
    let threads: Vec<_> = records.of_kind("thread").collect();
    assert_eq!(threads, [("t2", &json!({ "title": "Second" }))]);
}

#[test]
fn a_repeated_mutating_request_gets_its_first_response_again() {
    let steady = FakeSteady::new();
    let first = Outcome::Result(ResponseBody::TestIncremented { count: 1 });
    steady.respond(RequestBody::TestIncrement, first.clone());
    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let id = "0191e4a0-0000-7000-8000-000000000001".parse().unwrap();
    for _ in 0..2 {
        client.request_with_client_request_id(RequestBody::TestIncrement, Some(id));
        let ClientEvent::Response { outcome, .. } = next_event(&client) else {
            panic!("the request is answered");
        };
        assert_eq!(outcome, first);
    }
}

#[test]
fn every_request_is_recorded_including_those_the_session_answers() {
    let steady = FakeSteady::new();
    let client = steady.client();
    assert_eq!(next_event(&client), connected());
    let thread_id = ThreadId::new("01KCRT0000THREAD0000000009");
    client.request(RequestBody::Ping);
    let subscription_id = client.subscribe_thread_log(thread_id.clone(), None);
    client.request(RequestBody::TestIncrement);

    let increment = steady.wait_for_request(|body| *body == RequestBody::TestIncrement);
    assert!(increment.client_request_id.is_some());
    let bodies: Vec<_> = steady.requests().into_iter().map(|r| r.body).collect();
    assert_eq!(
        bodies,
        [
            RequestBody::Ping,
            RequestBody::Subscribe {
                subscription_id,
                stream: Stream::ThreadLog {
                    thread_id,
                    cursor: None,
                    tail: None,
                },
            },
            RequestBody::TestIncrement,
        ]
    );
}

#[test]
fn a_failed_assertion_in_a_response_fails_the_test() {
    let test = thread::spawn(|| {
        let steady = FakeSteady::new();
        steady.respond_with(|_, _| panic!("the wrong request"));
        let client = steady.client();
        client.request(RequestBody::TestIncrement);
        steady.wait_for_request(|body| *body == RequestBody::TestIncrement);
    });
    let panic = test.join().expect_err("the test fails");
    assert_eq!(panic.downcast_ref(), Some(&"the wrong request"));
}

#[test]
fn it_also_listens_on_a_unix_socket_for_the_real_connect_path() {
    let scratch = Scratch::new("fake-listen");
    let steady = FakeSteady::listen(scratch.socket(), build::current());
    let client = Client::connect_unix(
        ClientConfig::local(build::current(), ClientKind::Stead),
        scratch.socket(),
    );
    assert_eq!(next_event(&client), connected());
    drop(steady);
    assert_eq!(next_event(&client), ClientEvent::Disconnected);
    assert!(!scratch.socket().exists());
}
