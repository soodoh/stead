//! Golden JSON for the Environment index stream: its `subscribe`, and the snapshot and change
//! frames.

use serde_json::{Value, json};
use stead_protocol::ControlFrame;
use stead_protocol::environment_index::{IndexChange, IndexRecord};
use stead_protocol::request::{Request, RequestBody};
use stead_protocol::stream::{
    Cursor, EnvironmentIndexChange, EnvironmentIndexSnapshotChunk, EnvironmentIndexSnapshotEnd,
    Epoch, Stream,
};

/// Asserts that `frame` is exactly `golden` on the wire, both ways.
fn assert_golden(frame: ControlFrame, golden: Value) {
    assert_eq!(serde_json::to_value(&frame).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ControlFrame>(golden).unwrap(),
        frame
    );
}

const EPOCH: &str = "01KCRT0000EP0CH00000000001";

fn cursor(seq: u64) -> Cursor {
    Cursor {
        epoch: Epoch(EPOCH.parse().unwrap()),
        seq,
    }
}

fn subscribe(cursor: Option<Cursor>) -> ControlFrame {
    ControlFrame::Request(Request {
        id: 4,
        client_request_id: None,
        body: RequestBody::Subscribe {
            subscription_id: 9,
            stream: Stream::EnvironmentIndex { cursor },
        },
    })
}

#[test]
fn a_subscribe_says_where_the_client_stopped() {
    assert_golden(
        subscribe(Some(cursor(12))),
        json!({
            "type": "request",
            "id": 4,
            "body": {
                "type": "subscribe",
                "subscription_id": 9,
                "stream": {
                    "type": "environment_index",
                    "cursor": { "epoch": EPOCH, "seq": 12 },
                },
            },
        }),
    );
}

#[test]
fn a_subscribe_without_a_cursor_leaves_it_out() {
    assert_golden(
        subscribe(None),
        json!({
            "type": "request",
            "id": 4,
            "body": {
                "type": "subscribe",
                "subscription_id": 9,
                "stream": { "type": "environment_index" },
            },
        }),
    );
}

#[test]
fn a_snapshot_chunk_carries_some_of_the_records() {
    assert_golden(
        ControlFrame::EnvironmentIndexSnapshotChunk(EnvironmentIndexSnapshotChunk {
            subscription_id: 9,
            records: vec![IndexRecord {
                kind: "test_note".to_owned(),
                key: "n1".to_owned(),
                value: json!({ "type": "draft", "text": "Buy milk" }),
            }],
        }),
        json!({
            "type": "environment_index_snapshot_chunk",
            "subscription_id": 9,
            "records": [{
                "kind": "test_note",
                "key": "n1",
                "value": { "type": "draft", "text": "Buy milk" },
            }],
        }),
    );
}

#[test]
fn a_snapshot_ends_with_its_cursor() {
    assert_golden(
        ControlFrame::EnvironmentIndexSnapshotEnd(EnvironmentIndexSnapshotEnd {
            subscription_id: 9,
            cursor: cursor(4),
        }),
        json!({
            "type": "environment_index_snapshot_end",
            "subscription_id": 9,
            "cursor": { "epoch": EPOCH, "seq": 4 },
        }),
    );
}

#[test]
fn an_upsert_carries_its_cursor_and_the_whole_record() {
    assert_golden(
        ControlFrame::EnvironmentIndexChange(EnvironmentIndexChange {
            subscription_id: 9,
            cursor: cursor(5),
            change: IndexChange::Upsert {
                record: IndexRecord {
                    kind: "test_note".to_owned(),
                    key: "n1".to_owned(),
                    value: json!(null),
                },
            },
        }),
        json!({
            "type": "environment_index_change",
            "subscription_id": 9,
            "cursor": { "epoch": EPOCH, "seq": 5 },
            "change": {
                "type": "upsert",
                "record": { "kind": "test_note", "key": "n1", "value": null },
            },
        }),
    );
}

#[test]
fn a_delete_names_the_record_by_kind_and_key() {
    assert_golden(
        ControlFrame::EnvironmentIndexChange(EnvironmentIndexChange {
            subscription_id: 9,
            cursor: cursor(6),
            change: IndexChange::Delete {
                kind: "test_note".to_owned(),
                key: "n1".to_owned(),
            },
        }),
        json!({
            "type": "environment_index_change",
            "subscription_id": 9,
            "cursor": { "epoch": EPOCH, "seq": 6 },
            "change": { "type": "delete", "kind": "test_note", "key": "n1" },
        }),
    );
}
