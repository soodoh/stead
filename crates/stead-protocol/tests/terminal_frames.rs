//! Golden JSON for the Terminal stream: attaching, `terminal_resize`, their answers, and
//! `terminal_resync`.

use serde_json::{Value, json};
use stead_protocol::ControlFrame;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, Outcome, Request, RequestBody, Response, ResponseBody};
use stead_protocol::stream::{Stream, TerminalResync};
use stead_protocol::terminal::{
    ForegroundProgram, TERMINAL_RECORD_KIND, TerminalColourScheme, TerminalEndReason, TerminalId,
    TerminalKind, TerminalOnExit, TerminalPalette, TerminalRecord, TerminalRgb, TerminalSize,
    TerminalState,
};
use stead_protocol::thread_log::ThreadId;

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

#[test]
fn terminal_palette_does_not_mutate_and_round_trips() {
    let palette = TerminalPalette {
        foreground: TerminalRgb {
            r: 0xff,
            g: 0xff,
            b: 0xff,
        },
        background: TerminalRgb {
            r: 0x28,
            g: 0x2c,
            b: 0x34,
        },
        cursor: Some(TerminalRgb {
            r: 0x52,
            g: 0x8b,
            b: 0xff,
        }),
        ansi: vec![TerminalRgb { r: 0, g: 0, b: 0 }],
        scheme: TerminalColourScheme::Light,
    };
    let body = RequestBody::TerminalPalette { palette };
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
                "type": "terminal_palette",
                "palette": {
                    "foreground": { "r": 255, "g": 255, "b": 255 },
                    "background": { "r": 40, "g": 44, "b": 52 },
                    "cursor": { "r": 82, "g": 139, "b": 255 },
                    "ansi": [{ "r": 0, "g": 0, "b": 0 }],
                    "scheme": "light",
                },
            },
        }),
    );
    assert_golden(
        ControlFrame::Response(Response {
            id: 6,
            outcome: Outcome::Result(ResponseBody::TerminalPaletteSet),
        }),
        json!({ "type": "response", "id": 6, "result": { "type": "terminal_palette_set" } }),
    );
}

#[test]
fn terminal_restart_mutates_and_round_trips() {
    let body = RequestBody::TerminalRestart {
        terminal_id: TerminalId::new(TERMINAL),
    };
    assert!(body.mutates());
    assert_golden(
        ControlFrame::Request(Request {
            id: 7,
            client_request_id: Some("017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap()),
            body,
        }),
        json!({
            "type": "request",
            "id": 7,
            "client_request_id": "017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
            "body": {
                "type": "terminal_restart",
                "terminal_id": TERMINAL,
            },
        }),
    );
    assert_golden(
        ControlFrame::Response(Response {
            id: 7,
            outcome: Outcome::Result(ResponseBody::TerminalRestarted),
        }),
        json!({ "type": "response", "id": 7, "result": { "type": "terminal_restarted" } }),
    );
}

#[test]
fn terminal_index_record_and_error_codes_round_trip() {
    assert_eq!(TERMINAL_RECORD_KIND, "terminal");
    let record = TerminalRecord {
        id: TerminalId::new(TERMINAL),
        project_id: Some(ProjectId::new("01KCRT0000PROJ000000000001")),
        thread_id: Some(ThreadId::new("01KCRT0000THRD000000000001")),
        kind: TerminalKind::Shell,
        ephemeral: false,
        on_exit: TerminalOnExit::Keep,
        title: Some("vim".to_owned()),
        cwd: "/repo".to_owned(),
        foreground_program: Some(ForegroundProgram {
            name: "nvim".to_owned(),
            is_shell: false,
        }),
        size: size(120, 40),
        state: TerminalState::Ended {
            reason: TerminalEndReason::Exited { code: 0 },
        },
        attachable: true,
        bell_count: 2,
        output_count: 1024,
    };
    let golden = json!({
        "id": TERMINAL,
        "project_id": "01KCRT0000PROJ000000000001",
        "thread_id": "01KCRT0000THRD000000000001",
        "kind": "shell",
        "ephemeral": false,
        "on_exit": "keep",
        "title": "vim",
        "cwd": "/repo",
        "foreground_program": { "name": "nvim", "is_shell": false },
        "size": { "columns": 120, "rows": 40 },
        "state": { "type": "ended", "reason": { "type": "exited", "code": 0 } },
        "attachable": true,
        "bell_count": 2,
        "output_count": 1024,
    });
    assert_eq!(serde_json::to_value(&record).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<TerminalRecord>(golden).unwrap(),
        record
    );

    for (code, wire) in [
        (ErrorCode::TerminalNotAttachable, "terminal_not_attachable"),
        (ErrorCode::TerminalRunning, "terminal_running"),
        (ErrorCode::TerminalSpawnFailed, "terminal_spawn_failed"),
        (ErrorCode::InvalidPalette, "invalid_palette"),
    ] {
        assert_eq!(serde_json::to_value(code).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<ErrorCode>(json!(wire)).unwrap(),
            code
        );
    }
}
