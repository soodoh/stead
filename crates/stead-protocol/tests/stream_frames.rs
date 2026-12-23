//! Golden JSON for subscriptions and the Thread log stream: `subscribe` and `unsubscribe`,
//! their answers, and the snapshot and entry frames.

use serde_json::{Value, json};
use stead_protocol::request::{ErrorCode, Request, RequestBody, Response, ResponseBody};
use stead_protocol::stream::{
    Cursor, Epoch, Stream, ThreadLogEntry, ThreadLogSnapshotChunk, ThreadLogSnapshotEnd,
};
use stead_protocol::thread_log::{Entry, EntryBody, Item, ItemId, ItemKind, Origin, ThreadId};
use stead_protocol::{ControlFrame, Timestamp};

/// Asserts that `frame` is exactly `golden` on the wire, both ways.
fn assert_golden(frame: ControlFrame, golden: Value) {
    assert_eq!(serde_json::to_value(&frame).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ControlFrame>(golden).unwrap(),
        frame
    );
}

const THREAD: &str = "01KCRT0000THREAD0000000001";
const EPOCH: &str = "01KCRT0000EP0CH00000000001";

fn cursor(seq: u64) -> Cursor {
    Cursor {
        epoch: Epoch(EPOCH.parse().unwrap()),
        seq,
    }
}

fn message(text: &str) -> Item {
    Item {
        id: ItemId::new("01KCRT0000ITEM000000000003"),
        turn_id: None,
        scope: None,
        session_index: 0,
        anchor: None,
        origin: Origin::Live,
        rewound_by: None,
        resolution: None,
        kind: ItemKind::AssistantMessage {
            text: text.to_owned(),
        },
    }
}

#[test]
fn a_subscribe_with_a_cursor_names_the_thread_and_where_the_client_stopped() {
    assert_golden(
        ControlFrame::Request(Request {
            id: 4,
            client_request_id: None,
            body: RequestBody::Subscribe {
                subscription_id: 9,
                stream: Stream::ThreadLog {
                    thread_id: ThreadId::new(THREAD),
                    cursor: Some(cursor(12)),
                    tail: None,
                },
            },
        }),
        json!({
            "type": "request",
            "id": 4,
            "body": {
                "type": "subscribe",
                "subscription_id": 9,
                "stream": {
                    "type": "thread_log",
                    "thread_id": THREAD,
                    "cursor": { "epoch": EPOCH, "seq": 12 },
                },
            },
        }),
    );
}

#[test]
fn a_subscribe_without_a_cursor_leaves_it_out() {
    assert_golden(
        ControlFrame::Request(Request {
            id: 4,
            client_request_id: None,
            body: RequestBody::Subscribe {
                subscription_id: 9,
                stream: Stream::ThreadLog {
                    thread_id: ThreadId::new(THREAD),
                    cursor: None,
                    tail: None,
                },
            },
        }),
        json!({
            "type": "request",
            "id": 4,
            "body": {
                "type": "subscribe",
                "subscription_id": 9,
                "stream": { "type": "thread_log", "thread_id": THREAD },
            },
        }),
    );
}

#[test]
fn a_subscribe_to_a_tail_window_says_how_many_items() {
    assert_golden(
        ControlFrame::Request(Request {
            id: 4,
            client_request_id: None,
            body: RequestBody::Subscribe {
                subscription_id: 9,
                stream: Stream::ThreadLog {
                    thread_id: ThreadId::new(THREAD),
                    cursor: Some(cursor(12)),
                    tail: Some(50),
                },
            },
        }),
        json!({
            "type": "request",
            "id": 4,
            "body": {
                "type": "subscribe",
                "subscription_id": 9,
                "stream": {
                    "type": "thread_log",
                    "thread_id": THREAD,
                    "cursor": { "epoch": EPOCH, "seq": 12 },
                    "tail": 50,
                },
            },
        }),
    );
}

#[test]
fn a_page_request_names_the_item_to_page_back_from() {
    let body = RequestBody::ThreadLogPage {
        subscription_id: 9,
        before: ItemId::new("01KCRT0000ITEM000000000004"),
        limit: 50,
    };
    assert!(!body.mutates());
    assert_golden(
        ControlFrame::Request(Request {
            id: 6,
            client_request_id: None,
            body,
        }),
        json!({
            "type": "request",
            "id": 6,
            "body": {
                "type": "thread_log_page",
                "subscription_id": 9,
                "before": "01KCRT0000ITEM000000000004",
                "limit": 50,
            },
        }),
    );
}

#[test]
fn a_page_carries_folded_items_and_whether_there_are_older_ones() {
    assert_golden(
        ControlFrame::Response(Response {
            id: 6,
            outcome: stead_protocol::request::Outcome::Result(ResponseBody::ThreadLogPage {
                items: vec![message("I'll run the tests.")],
                has_older: true,
            }),
        }),
        json!({
            "type": "response",
            "id": 6,
            "result": {
                "type": "thread_log_page",
                "items": [{
                    "id": "01KCRT0000ITEM000000000003",
                    "session_index": 0,
                    "origin": "live",
                    "type": "assistant_message",
                    "text": "I'll run the tests.",
                }],
                "has_older": true,
            },
        }),
    );
}

#[test]
fn subscribing_and_unsubscribing_do_not_mutate() {
    let subscribe = RequestBody::Subscribe {
        subscription_id: 1,
        stream: Stream::Unsupported,
    };
    assert!(!subscribe.mutates());
    assert!(!RequestBody::Unsubscribe { subscription_id: 1 }.mutates());
}

#[test]
fn a_stream_this_build_does_not_know_decodes_as_unsupported() {
    let frame: ControlFrame = serde_json::from_value(json!({
        "type": "request",
        "id": 1,
        "body": {
            "type": "subscribe",
            "subscription_id": 2,
            "stream": { "type": "future_stream", "detail": 3 },
        },
    }))
    .unwrap();
    assert_eq!(
        frame,
        ControlFrame::Request(Request {
            id: 1,
            client_request_id: None,
            body: RequestBody::Subscribe {
                subscription_id: 2,
                stream: Stream::Unsupported,
            },
        })
    );
}

#[test]
fn an_unsubscribe_names_the_subscription() {
    assert_golden(
        ControlFrame::Request(Request {
            id: 5,
            client_request_id: None,
            body: RequestBody::Unsubscribe { subscription_id: 9 },
        }),
        json!({
            "type": "request",
            "id": 5,
            "body": { "type": "unsubscribe", "subscription_id": 9 },
        }),
    );
}

#[test]
fn the_answers_to_subscribe_and_unsubscribe() {
    assert_golden(
        ControlFrame::Response(Response {
            id: 4,
            outcome: stead_protocol::request::Outcome::Result(ResponseBody::Subscribed),
        }),
        json!({ "type": "response", "id": 4, "result": { "type": "subscribed" } }),
    );
    assert_golden(
        ControlFrame::Response(Response {
            id: 5,
            outcome: stead_protocol::request::Outcome::Result(ResponseBody::Unsubscribed),
        }),
        json!({ "type": "response", "id": 5, "result": { "type": "unsubscribed" } }),
    );
}

#[test]
fn the_stream_error_codes() {
    let codes = [
        (ErrorCode::UnknownStream, "unknown_stream"),
        (ErrorCode::UnknownThread, "unknown_thread"),
        (ErrorCode::SubscriptionIdInUse, "subscription_id_in_use"),
        (ErrorCode::UnknownSubscription, "unknown_subscription"),
        (ErrorCode::UnknownItem, "unknown_item"),
        (ErrorCode::ItemTooLarge, "item_too_large"),
    ];
    for (code, name) in codes {
        assert_eq!(serde_json::to_value(code).unwrap(), json!(name));
        assert_eq!(
            serde_json::from_value::<ErrorCode>(json!(name)).unwrap(),
            code
        );
    }
}

#[test]
fn a_snapshot_chunk_carries_some_of_the_folded_items() {
    assert_golden(
        ControlFrame::ThreadLogSnapshotChunk(ThreadLogSnapshotChunk {
            subscription_id: 9,
            items: vec![message("I'll run the tests.")],
        }),
        json!({
            "type": "thread_log_snapshot_chunk",
            "subscription_id": 9,
            "items": [{
                "id": "01KCRT0000ITEM000000000003",
                "session_index": 0,
                "origin": "live",
                "type": "assistant_message",
                "text": "I'll run the tests.",
            }],
        }),
    );
}

#[test]
fn a_snapshot_ends_with_its_cursor() {
    assert_golden(
        ControlFrame::ThreadLogSnapshotEnd(ThreadLogSnapshotEnd {
            subscription_id: 9,
            cursor: cursor(4),
        }),
        json!({
            "type": "thread_log_snapshot_end",
            "subscription_id": 9,
            "cursor": { "epoch": EPOCH, "seq": 4 },
        }),
    );
}

#[test]
fn an_entry_frame_carries_its_cursor_and_the_entry() {
    let timestamp: Timestamp = "2026-12-18T09:30:03.000Z".parse().unwrap();
    assert_golden(
        ControlFrame::ThreadLogEntry(Box::new(ThreadLogEntry {
            subscription_id: 9,
            cursor: cursor(3),
            entry: Entry {
                seq: 3,
                timestamp,
                turn_id: None,
                body: EntryBody::Create {
                    item: message("I'll run"),
                },
            },
        })),
        json!({
            "type": "thread_log_entry",
            "subscription_id": 9,
            "cursor": { "epoch": EPOCH, "seq": 3 },
            "entry": {
                "seq": 3,
                "timestamp": "2026-12-18T09:30:03.000Z",
                "body": {
                    "type": "create",
                    "item": {
                        "id": "01KCRT0000ITEM000000000003",
                        "session_index": 0,
                        "origin": "live",
                        "type": "assistant_message",
                        "text": "I'll run",
                    },
                },
            },
        }),
    );
}
