//! Golden JSON for the Terminal stream: attaching, `terminal_resize`, their answers, and
//! `terminal_resync`.

use serde_json::{Value, json};
use stead_protocol::ControlFrame;
use stead_protocol::request::{ErrorCode, Outcome, Request, RequestBody, Response, ResponseBody};
use stead_protocol::stream::{Stream, TerminalResync};
use stead_protocol::terminal::{TerminalId, TerminalSize};

/// Asserts that `frame` is exactly `golden` on the wire, both ways.
fn assert_golden(frame: ControlFrame, golden: Value) {
    assert_eq!(serde_json::to_value(&frame).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ControlFrame>(golden).unwrap(),
        frame
    );
}

const TERMINAL: &str = "01KCRT0000TERM000000000001";

fn size(columns: u16, rows: u16) -> TerminalSize {
    TerminalSize::new(columns, rows).unwrap()
}

#[test]
fn attaching_subscribes_to_the_terminal_with_the_views_size() {
    let body = RequestBody::Subscribe {
        subscription_id: 9,
        stream: Stream::Terminal {
            terminal_id: TerminalId::new(TERMINAL),
            size: size(120, 40),
        },
    };
    assert!(!body.mutates());
    assert_golden(
        ControlFrame::Request(Request {
            id: 4,
            client_request_id: None,
            body,
        }),
        json!({
            "type": "request",
            "id": 4,
            "body": {
                "type": "subscribe",
                "subscription_id": 9,
                "stream": {
                    "type": "terminal",
                    "terminal_id": TERMINAL,
                    "size": { "columns": 120, "rows": 40 },
                },
            },
        }),
    );
}

#[test]
fn the_attach_answer_carries_the_terminals_size_and_its_snapshots_length() {
    assert_golden(
        ControlFrame::Response(Response {
            id: 4,
            outcome: Outcome::Result(ResponseBody::TerminalAttached {
                size: size(120, 40),
                snapshot_len: 5120,
            }),
        }),
        json!({
            "type": "response",
            "id": 4,
            "result": {
                "type": "terminal_attached",
                "size": { "columns": 120, "rows": 40 },
                "snapshot_len": 5120,
            },
        }),
    );
}

#[test]
fn a_resize_names_the_subscription_and_does_not_mutate() {
    let body = RequestBody::TerminalResize {
        subscription_id: 9,
        size: size(80, 24),
    };
    assert!(!body.mutates());
    assert_golden(
        ControlFrame::Request(Request {
            id: 5,
            client_request_id: None,
            body,
        }),
        json!({
            "type": "request",
            "id": 5,
            "body": {
                "type": "terminal_resize",
                "subscription_id": 9,
                "size": { "columns": 80, "rows": 24 },
            },
        }),
    );
    assert_golden(
        ControlFrame::Response(Response {
            id: 5,
            outcome: Outcome::Result(ResponseBody::TerminalResized),
        }),
        json!({ "type": "response", "id": 5, "result": { "type": "terminal_resized" } }),
    );
}

#[test]
fn a_resync_carries_the_new_size_and_its_snapshots_length() {
    assert_golden(
        ControlFrame::TerminalResync(TerminalResync {
            subscription_id: 9,
            size: size(80, 24),
            snapshot_len: 2048,
        }),
        json!({
            "type": "terminal_resync",
            "subscription_id": 9,
            "size": { "columns": 80, "rows": 24 },
            "snapshot_len": 2048,
        }),
    );
}

#[test]
fn a_terminal_has_at_least_one_column_and_one_row() {
    assert_eq!(TerminalSize::new(0, 24), None);
    assert_eq!(TerminalSize::new(80, 0), None);
    for empty in [
        json!({ "columns": 0, "rows": 24 }),
        json!({ "columns": 80, "rows": 0 }),
    ] {
        assert!(serde_json::from_value::<TerminalSize>(empty).is_err());
    }
}

#[test]
fn an_attach_to_a_terminal_steady_does_not_have_has_its_own_error_code() {
    let golden = json!("unknown_terminal");
    assert_eq!(
        serde_json::to_value(ErrorCode::UnknownTerminal).unwrap(),
        golden
    );
    assert_eq!(
        serde_json::from_value::<ErrorCode>(golden).unwrap(),
        ErrorCode::UnknownTerminal
    );
}
