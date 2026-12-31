//! Golden JSON for the Terminal stream: attaching, `terminal_resize`, their answers, and
//! `terminal_resync`.

use serde_json::{Value, json};
use stead_protocol::ControlFrame;
use stead_protocol::layout::{LayoutOp, SplitDirection, TabId, TabPosition, ThreadLayout};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{ErrorCode, Outcome, Request, RequestBody, Response, ResponseBody};
use stead_protocol::stream::{Stream, TerminalResync};
use stead_protocol::terminal::{
    ForegroundProgram, MAX_INPUT_FILE_LEN, MAX_INPUT_FILE_NAME_LEN, NewTabPosition,
    TERMINAL_RECORD_KIND, TerminalColourScheme, TerminalEndReason, TerminalId, TerminalInputFile,
    TerminalKind, TerminalOnExit, TerminalOpen, TerminalOpenPlacement, TerminalPalette,
    TerminalRecord, TerminalRgb, TerminalSize, TerminalState,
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
        (ErrorCode::InvalidCommand, "invalid_command"),
        (ErrorCode::InvalidInputFile, "invalid_input_file"),
        (ErrorCode::InvalidPlacement, "invalid_placement"),
        (ErrorCode::InvalidLayout, "invalid_layout"),
        (ErrorCode::NonTerminalTabEdit, "non_terminal_tab_edit"),
        (ErrorCode::LayoutTooLarge, "layout_too_large"),
        (ErrorCode::ThreadNotOpen, "thread_not_open"),
    ] {
        assert_eq!(serde_json::to_value(code).unwrap(), json!(wire));
        assert_eq!(
            serde_json::from_value::<ErrorCode>(json!(wire)).unwrap(),
            code
        );
    }
}

#[test]
fn terminal_open_mutates_and_round_trips_all_placements_and_input_file() {
    assert_eq!(MAX_INPUT_FILE_LEN, 8 * 1024 * 1024);
    assert_eq!(MAX_INPUT_FILE_NAME_LEN, 128);

    let full = RequestBody::TerminalOpen(Box::new(TerminalOpen {
        project_id: Some(ProjectId::new("01KCRT0000PROJ000000000001")),
        thread_id: Some(ThreadId::new("01KCRT0000THRD000000000001")),
        cwd: Some("/repo".to_owned()),
        command: Some("$EDITOR {file}".to_owned()),
        on_exit: TerminalOnExit::Close,
        input_file: Some(TerminalInputFile {
            name: "scrollback.txt".to_owned(),
            bytes: b"hello\x00world!".to_vec(),
        }),
        ephemeral: false,
        placement: Some(TerminalOpenPlacement::NewTab {
            position: NewTabPosition::After {
                tab_id: TabId::new("tab_01"),
            },
        }),
    }));
    assert!(full.mutates());
    assert_golden(
        ControlFrame::Request(Request {
            id: 10,
            client_request_id: Some("017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap()),
            body: full,
        }),
        json!({
            "type": "request",
            "id": 10,
            "client_request_id": "017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
            "body": {
                "type": "terminal_open",
                "project_id": "01KCRT0000PROJ000000000001",
                "thread_id": "01KCRT0000THRD000000000001",
                "cwd": "/repo",
                "command": "$EDITOR {file}",
                "on_exit": "close",
                "input_file": {
                    "name": "scrollback.txt",
                    "bytes": "aGVsbG8Ad29ybGQh",
                },
                "ephemeral": false,
                "placement": {
                    "type": "new_tab",
                    "position": { "type": "after", "tab_id": "tab_01" },
                },
            },
        }),
    );

    // Minimal ephemeral open without Project, Thread, cwd, command, input_file, or placement.
    let minimal_json = json!({
        "type": "request",
        "id": 11,
        "client_request_id": "017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
        "body": {
            "type": "terminal_open",
            "ephemeral": true,
        },
    });
    let decoded: ControlFrame = serde_json::from_value(minimal_json).unwrap();
    assert_eq!(
        decoded,
        ControlFrame::Request(Request {
            id: 11,
            client_request_id: Some("017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap()),
            body: RequestBody::TerminalOpen(Box::new(TerminalOpen {
                ephemeral: true,
                ..TerminalOpen::default()
            })),
        })
    );

    // Every placement shape round-trips.
    for (placement, golden) in [
        (
            TerminalOpenPlacement::ConversationPane,
            json!({ "type": "conversation_pane" }),
        ),
        (
            TerminalOpenPlacement::NewTab {
                position: NewTabPosition::End,
            },
            json!({ "type": "new_tab", "position": { "type": "end" } }),
        ),
        (
            TerminalOpenPlacement::NewTab {
                position: NewTabPosition::AfterConversation,
            },
            json!({ "type": "new_tab", "position": { "type": "after_conversation" } }),
        ),
        (
            TerminalOpenPlacement::Split {
                terminal_id: TerminalId::new(TERMINAL),
                direction: SplitDirection::Beside,
            },
            json!({ "type": "split", "terminal_id": TERMINAL, "direction": "beside" }),
        ),
        (
            TerminalOpenPlacement::Split {
                terminal_id: TerminalId::new(TERMINAL),
                direction: SplitDirection::Below,
            },
            json!({ "type": "split", "terminal_id": TERMINAL, "direction": "below" }),
        ),
    ] {
        assert_eq!(serde_json::to_value(&placement).unwrap(), golden);
        assert_eq!(
            serde_json::from_value::<TerminalOpenPlacement>(golden).unwrap(),
            placement
        );
    }

    // `new_tab` with omitted `position` defaults to `end`.
    assert_eq!(
        serde_json::from_value::<TerminalOpenPlacement>(json!({ "type": "new_tab" })).unwrap(),
        TerminalOpenPlacement::NewTab {
            position: NewTabPosition::End,
        }
    );

    // Each position is one of the layout's.
    for (wire, layout) in [
        (
            NewTabPosition::AfterConversation,
            TabPosition::AfterConversation,
        ),
        (
            NewTabPosition::After {
                tab_id: TabId::new("tab_02"),
            },
            TabPosition::After(TabId::new("tab_02")),
        ),
        (NewTabPosition::End, TabPosition::End),
    ] {
        assert_eq!(TabPosition::from(wire), layout);
    }

    assert_golden(
        ControlFrame::Response(Response {
            id: 10,
            outcome: Outcome::Result(ResponseBody::TerminalOpened {
                terminal_id: TerminalId::new(TERMINAL),
            }),
        }),
        json!({
            "type": "response",
            "id": 10,
            "result": {
                "type": "terminal_opened",
                "terminal_id": TERMINAL,
            },
        }),
    );
}

#[test]
fn an_input_files_bytes_are_padded_standard_base64() {
    let file = |bytes: &[u8]| TerminalInputFile {
        name: "data.bin".to_owned(),
        bytes: bytes.to_vec(),
    };
    for (bytes, encoded) in [
        (&b""[..], ""),
        (b"f", "Zg=="),
        (b"fo", "Zm8="),
        (b"foo", "Zm9v"),
        (&[0xfb, 0xff, 0xfe], "+//+"),
    ] {
        let value = json!({ "name": "data.bin", "bytes": encoded });
        assert_eq!(serde_json::to_value(file(bytes)).unwrap(), value);
        assert_eq!(
            serde_json::from_value::<TerminalInputFile>(value).unwrap(),
            file(bytes)
        );
    }
    for (bad, why) in [
        ("Zg", "no padding"),
        ("Zm=v", "padding before the end"),
        ("Zh==", "bits left over"),
        ("-__-", "the URL-safe alphabet"),
        ("Zm9v\n", "whitespace"),
    ] {
        let value = json!({ "name": "data.bin", "bytes": bad });
        let decoded = serde_json::from_value::<TerminalInputFile>(value);
        assert!(decoded.is_err(), "{why} was accepted");
    }
}

#[test]
fn terminal_close_mutates_and_round_trips() {
    let body = RequestBody::TerminalClose {
        terminal_id: TerminalId::new(TERMINAL),
    };
    assert!(body.mutates());
    assert_golden(
        ControlFrame::Request(Request {
            id: 12,
            client_request_id: Some("017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap()),
            body,
        }),
        json!({
            "type": "request",
            "id": 12,
            "client_request_id": "017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
            "body": {
                "type": "terminal_close",
                "terminal_id": TERMINAL,
            },
        }),
    );
    assert_golden(
        ControlFrame::Response(Response {
            id: 12,
            outcome: Outcome::Result(ResponseBody::TerminalClosed),
        }),
        json!({ "type": "response", "id": 12, "result": { "type": "terminal_closed" } }),
    );
}

#[test]
fn open_items_layout_edit_mutates_and_round_trips_edited_and_conflict() {
    let mut layout = LayoutOp::OpenTab {
        tab: TabId::new("tab_01"),
        terminal: TerminalId::new(TERMINAL),
        position: TabPosition::End,
    }
    .apply(&ThreadLayout::new())
    .unwrap();
    layout.revision = 3;

    let body = RequestBody::OpenItemsLayoutEdit {
        project_id: ProjectId::new("01KCRT0000PROJ000000000001"),
        thread_id: ThreadId::new("01KCRT0000THRD000000000001"),
        base_revision: 3,
        layout: Box::new(layout.clone()),
    };
    assert!(body.mutates());
    assert_golden(
        ControlFrame::Request(Request {
            id: 13,
            client_request_id: Some("017f22e2-79b0-7cc3-98c4-dc0c0c07398f".parse().unwrap()),
            body,
        }),
        json!({
            "type": "request",
            "id": 13,
            "client_request_id": "017f22e2-79b0-7cc3-98c4-dc0c0c07398f",
            "body": {
                "type": "open_items_layout_edit",
                "project_id": "01KCRT0000PROJ000000000001",
                "thread_id": "01KCRT0000THRD000000000001",
                "base_revision": 3,
                "layout": {
                    "version": 1,
                    "revision": 3,
                    "conversation_pane": null,
                    "tabs": [
                        {
                            "id": "tab_01",
                            "kind": "terminal",
                            "name": null,
                            "root": { "pane": TERMINAL },
                        },
                    ],
                },
            },
        }),
    );

    assert_golden(
        ControlFrame::Response(Response {
            id: 13,
            outcome: Outcome::Result(ResponseBody::OpenItemsLayoutEdited { revision: 4 }),
        }),
        json!({
            "type": "response",
            "id": 13,
            "result": {
                "type": "open_items_layout_edited",
                "revision": 4,
            },
        }),
    );

    let mut latest = layout;
    latest.revision = 5;
    assert_golden(
        ControlFrame::Response(Response {
            id: 14,
            outcome: Outcome::Result(ResponseBody::OpenItemsLayoutConflict {
                latest: Box::new(latest),
            }),
        }),
        json!({
            "type": "response",
            "id": 14,
            "result": {
                "type": "open_items_layout_conflict",
                "latest": {
                    "version": 1,
                    "revision": 5,
                    "conversation_pane": null,
                    "tabs": [
                        {
                            "id": "tab_01",
                            "kind": "terminal",
                            "name": null,
                            "root": { "pane": TERMINAL },
                        },
                    ],
                },
            },
        }),
    );
}

#[test]
fn terminal_end_reason_stopped_by_user_round_trips() {
    let reason = TerminalEndReason::StoppedByUser;
    let golden = json!({ "type": "stopped_by_user" });
    assert_eq!(serde_json::to_value(&reason).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<TerminalEndReason>(golden).unwrap(),
        reason
    );
}
