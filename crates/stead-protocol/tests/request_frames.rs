//! Golden JSON for the request envelope: `request` and `response`, with a result or a typed
//! error. Also of the record that says what is wrong with Steady's settings.

use serde_json::{Value, json};
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    ErrorCode, Outcome, Page, Request, RequestBody, RequestError, Response, ResponseBody,
    ViewedObject,
};
use stead_protocol::settings::{
    SecretText, SettingsEdit, SettingsRevision, SettingsScope, SettingsStatus,
};
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::{SubagentId, ThreadId};
use stead_protocol::{CloseReason, ControlFrame};

/// Asserts that `frame` is exactly `golden` on the wire, both ways.
fn assert_golden(frame: ControlFrame, golden: Value) {
    assert_eq!(serde_json::to_value(&frame).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ControlFrame>(golden).unwrap(),
        frame
    );
}

const CLIENT_REQUEST_ID: &str = "017f22e2-79b0-7cc3-98c4-dc0c0c07398f";

#[test]
fn a_request_carries_its_connection_scoped_id_and_body() {
    assert_golden(
        ControlFrame::Request(Request {
            id: 7,
            client_request_id: None,
            body: RequestBody::Ping,
        }),
        json!({ "type": "request", "id": 7, "body": { "type": "ping" } }),
    );
}

#[test]
fn a_mutating_request_also_carries_its_client_request_id() {
    assert_golden(
        ControlFrame::Request(Request {
            id: 8,
            client_request_id: Some(CLIENT_REQUEST_ID.parse().unwrap()),
            body: RequestBody::TestIncrement,
        }),
        json!({
            "type": "request",
            "id": 8,
            "client_request_id": CLIENT_REQUEST_ID,
            "body": { "type": "test_increment" },
        }),
    );
}

#[test]
fn a_request_body_this_build_does_not_know_decodes_as_unsupported() {
    let frame: ControlFrame = serde_json::from_value(json!({
        "type": "request",
        "id": 1,
        "body": { "type": "future_request", "detail": 3 },
    }))
    .unwrap();
    assert_eq!(
        frame,
        ControlFrame::Request(Request {
            id: 1,
            client_request_id: None,
            body: RequestBody::Unsupported,
        })
    );
}

#[test]
fn each_request_body_declares_whether_it_mutates() {
    assert!(!RequestBody::Ping.mutates());
    assert!(!RequestBody::Unsupported.mutates());
    assert!(RequestBody::TestIncrement.mutates());
}

#[test]
fn a_response_carries_the_request_id_and_a_result() {
    assert_golden(
        ControlFrame::Response(Response {
            id: 7,
            outcome: Outcome::Result(ResponseBody::Pong),
        }),
        json!({ "type": "response", "id": 7, "result": { "type": "pong" } }),
    );
    assert_golden(
        ControlFrame::Response(Response {
            id: 8,
            outcome: Outcome::Result(ResponseBody::TestIncremented { count: 2 }),
        }),
        json!({
            "type": "response",
            "id": 8,
            "result": { "type": "test_incremented", "count": 2 },
        }),
    );
}

#[test]
fn a_settings_schema_request_is_answered_with_the_schema() {
    assert_golden(
        ControlFrame::Request(Request {
            id: 7,
            client_request_id: None,
            body: RequestBody::SettingsSchema,
        }),
        json!({ "type": "request", "id": 7, "body": { "type": "settings_schema" } }),
    );
    assert!(!RequestBody::SettingsSchema.mutates());
    let schema = json!({ "type": "object", "properties": {} });
    assert_golden(
        ControlFrame::Response(Response {
            id: 7,
            outcome: Outcome::Result(ResponseBody::SettingsSchema {
                schema: schema.clone(),
            }),
        }),
        json!({
            "type": "response",
            "id": 7,
            "result": { "type": "settings_schema", "schema": schema },
        }),
    );
}

/// Asserts what `body` is on the wire, and whether it mutates.
#[track_caller]
fn assert_request(body: RequestBody, mutates: bool, golden: Value) {
    assert_eq!(body.mutates(), mutates);
    assert_golden(
        ControlFrame::Request(Request {
            id: 7,
            client_request_id: None,
            body,
        }),
        json!({ "type": "request", "id": 7, "body": golden }),
    );
}

#[track_caller]
fn assert_result(result: ResponseBody, golden: Value) {
    assert_golden(
        ControlFrame::Response(Response {
            id: 7,
            outcome: Outcome::Result(result),
        }),
        json!({ "type": "response", "id": 7, "result": golden }),
    );
}

#[test]
fn the_settings_are_read_and_changed_by_revision() {
    let revision = || SettingsRevision::new("5f2b");
    assert_request(
        RequestBody::SettingsText,
        false,
        json!({ "type": "settings_text" }),
    );
    assert_result(
        ResponseBody::SettingsText {
            revision: revision(),
            text: "keep_awake = true".to_owned(),
        },
        json!({ "type": "settings_text", "revision": "5f2b", "text": "keep_awake = true" }),
    );
    assert_request(
        RequestBody::SettingsReplace {
            base: revision(),
            text: "# none".to_owned(),
        },
        true,
        json!({ "type": "settings_replace", "base": "5f2b", "text": "# none" }),
    );
    assert_result(
        ResponseBody::SettingsWritten {
            revision: revision(),
        },
        json!({ "type": "settings_written", "revision": "5f2b" }),
    );
    let key = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect();
    assert_request(
        RequestBody::SettingsEdit {
            base: revision(),
            edits: vec![
                SettingsEdit::Set {
                    scope: SettingsScope::Environment,
                    key: key(&["archive", "after_days"]),
                    value: json!(3),
                },
                SettingsEdit::Clear {
                    scope: SettingsScope::Project {
                        repo_path: "/code/stead".to_owned(),
                    },
                    key: key(&["archive"]),
                },
                SettingsEdit::AddProfile {
                    slug: "work".to_owned(),
                },
                SettingsEdit::RenameProfile {
                    from: "work".to_owned(),
                    to: "job".to_owned(),
                },
                SettingsEdit::Set {
                    scope: SettingsScope::Profile {
                        slug: "job".to_owned(),
                    },
                    key: key(&["args"]),
                    value: json!(["-v"]),
                },
                SettingsEdit::RemoveProfile {
                    slug: "old".to_owned(),
                },
            ],
        },
        true,
        json!({
            "type": "settings_edit",
            "base": "5f2b",
            "edits": [
                {
                    "type": "set",
                    "scope": { "type": "environment" },
                    "key": ["archive", "after_days"],
                    "value": 3,
                },
                {
                    "type": "clear",
                    "scope": { "type": "project", "repo_path": "/code/stead" },
                    "key": ["archive"],
                },
                { "type": "add_profile", "slug": "work" },
                { "type": "rename_profile", "from": "work", "to": "job" },
                {
                    "type": "set",
                    "scope": { "type": "profile", "slug": "job" },
                    "key": ["args"],
                    "value": ["-v"],
                },
                { "type": "remove_profile", "slug": "old" },
            ],
        }),
    );

    // A newer client's edit doesn't end the connection.
    let edit: SettingsEdit = serde_json::from_value(json!({ "type": "sort", "by": 1 })).unwrap();
    assert_eq!(edit, SettingsEdit::Unsupported);
    let scope: SettingsScope =
        serde_json::from_value(json!({ "type": "thread", "id": 1 })).unwrap();
    assert_eq!(scope, SettingsScope::Unsupported);
}

#[test]
fn a_secret_is_sent_but_never_answered_or_printed() {
    let set = RequestBody::SecretSet {
        name: "proxy".to_owned(),
        value: SecretText("hunter2".to_owned()),
    };
    assert!(!format!("{set:?}").contains("hunter2"));
    assert_request(
        set,
        true,
        json!({ "type": "secret_set", "name": "proxy", "value": "hunter2" }),
    );
    assert_result(ResponseBody::SecretSet, json!({ "type": "secret_set" }));
    assert_request(
        RequestBody::SecretList,
        false,
        json!({ "type": "secret_list" }),
    );
    assert_result(
        ResponseBody::SecretList {
            names: vec!["proxy".to_owned()],
        },
        json!({ "type": "secret_list", "names": ["proxy"] }),
    );
    assert_request(
        RequestBody::SecretRemove {
            name: "proxy".to_owned(),
        },
        true,
        json!({ "type": "secret_remove", "name": "proxy" }),
    );
    assert_result(
        ResponseBody::SecretRemoved,
        json!({ "type": "secret_removed" }),
    );
}

#[test]
fn a_view_activity_names_the_object_that_a_view_shows() {
    for (page, name) in [
        (Page::Workflows, "workflows"),
        (Page::PullRequests, "pull_requests"),
        (Page::Issues, "issues"),
        (Page::Usage, "usage"),
    ] {
        let body = RequestBody::ViewActivity {
            object: ViewedObject::Page { page },
            focused: true,
            last_input: "2026-12-24T12:00:00.000Z".parse().unwrap(),
        };
        assert!(!body.mutates());
        assert_golden(
            ControlFrame::Request(Request {
                id: 7,
                client_request_id: None,
                body,
            }),
            json!({
                "type": "request",
                "id": 7,
                "body": {
                    "type": "view_activity",
                    "object": { "type": "page", "page": name },
                    "focused": true,
                    "last_input": "2026-12-24T12:00:00.000Z",
                },
            }),
        );
    }
    assert_golden(
        ControlFrame::Response(Response {
            id: 7,
            outcome: Outcome::Result(ResponseBody::ViewActivityNoted),
        }),
        json!({ "type": "response", "id": 7, "result": { "type": "view_activity_noted" } }),
    );

    // A newer client's object doesn't end the connection.
    for object in [
        json!({ "type": "hologram", "id": 3 }),
        json!({ "type": "page", "page": "holograms" }),
    ] {
        let object: ViewedObject = serde_json::from_value(object).unwrap();
        assert_eq!(object, ViewedObject::Unsupported);
    }
}

#[test]
fn view_activity_and_view_close_carry_threads_and_projects() {
    let thread_id = ThreadId::new("01HF7YAT00TESTTHREAD000000");
    let project_id = ProjectId::new("01HF7YAT00TESTPROJECT00000");
    for (object, golden_object) in [
        (
            ViewedObject::Thread {
                thread_id: thread_id.clone(),
            },
            json!({ "type": "thread", "thread_id": "01HF7YAT00TESTTHREAD000000" }),
        ),
        (
            ViewedObject::Project {
                project_id: project_id.clone(),
            },
            json!({ "type": "project", "project_id": "01HF7YAT00TESTPROJECT00000" }),
        ),
    ] {
        let activity = RequestBody::ViewActivity {
            object: object.clone(),
            focused: false,
            last_input: "2026-12-24T12:00:00.000Z".parse().unwrap(),
        };
        assert!(!activity.mutates());
        assert_golden(
            ControlFrame::Request(Request {
                id: 8,
                client_request_id: None,
                body: activity,
            }),
            json!({
                "type": "request",
                "id": 8,
                "body": {
                    "type": "view_activity",
                    "object": golden_object,
                    "focused": false,
                    "last_input": "2026-12-24T12:00:00.000Z",
                },
            }),
        );

        let close = RequestBody::ViewClose { object };
        assert!(!close.mutates());
        assert_golden(
            ControlFrame::Request(Request {
                id: 9,
                client_request_id: None,
                body: close,
            }),
            json!({
                "type": "request",
                "id": 9,
                "body": {
                    "type": "view_close",
                    "object": golden_object,
                },
            }),
        );
    }
    assert_golden(
        ControlFrame::Response(Response {
            id: 9,
            outcome: Outcome::Result(ResponseBody::ViewClosed),
        }),
        json!({ "type": "response", "id": 9, "result": { "type": "view_closed" } }),
    );
}

#[test]
fn view_activity_and_view_close_carry_subagent_terminal_needs_you_and_settings() {
    let thread_id = ThreadId::new("01HF7YAT00TESTTHREAD000000");
    let subagent_id = SubagentId::new("01HF7YAT00TESTSUBAGENT0000");
    let terminal_id = TerminalId::new("01HF7YAT00TESTTERMINAL0000");
    for (object, golden_object) in [
        (
            ViewedObject::Subagent {
                thread_id,
                subagent_id,
            },
            json!({
                "type": "subagent",
                "thread_id": "01HF7YAT00TESTTHREAD000000",
                "subagent_id": "01HF7YAT00TESTSUBAGENT0000",
            }),
        ),
        (
            ViewedObject::Terminal { terminal_id },
            json!({ "type": "terminal", "terminal_id": "01HF7YAT00TESTTERMINAL0000" }),
        ),
        (ViewedObject::NeedsYou, json!({ "type": "needs_you" })),
        (ViewedObject::Settings, json!({ "type": "settings" })),
    ] {
        assert_request(
            RequestBody::ViewActivity {
                object: object.clone(),
                focused: true,
                last_input: "2026-12-24T12:00:00.000Z".parse().unwrap(),
            },
            false,
            json!({
                "type": "view_activity",
                "object": golden_object,
                "focused": true,
                "last_input": "2026-12-24T12:00:00.000Z",
            }),
        );
        assert_request(
            RequestBody::ViewClose { object },
            false,
            json!({
                "type": "view_close",
                "object": golden_object,
            }),
        );
    }
}

#[test]
fn view_activity_and_view_close_are_dropped_while_disconnected() {
    use stead_protocol::Nonce;
    use stead_protocol::client::{ClientConfig, ClientSession};
    use stead_protocol::handshake::{Build, ClientKind, ServerHello};

    let build = Build {
        version: "0.1.0".to_owned(),
        git_sha: "0000000000000000000000000000000000000000".to_owned(),
    };
    let mut session = ClientSession::new(ClientConfig::local(build.clone(), ClientKind::Stead));
    // While disconnected, view_activity and view_close are never queued for the next connection.
    session.request(
        RequestBody::ViewActivity {
            object: ViewedObject::NeedsYou,
            focused: true,
            last_input: "2026-12-24T12:00:00.000Z".parse().unwrap(),
        },
        None,
    );
    session.request(
        RequestBody::ViewClose {
            object: ViewedObject::Settings,
        },
        None,
    );
    session.connected();
    session.handle_frame(stead_protocol::codec::Frame::Control(
        ControlFrame::ServerHello(ServerHello {
            protocol_major: stead_protocol::handshake::PROTOCOL_MAJOR,
            build,
            environment_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
            capabilities: Default::default(),
            nonce: Nonce::from_bytes([1; Nonce::LEN]),
        }),
    ));
    let _ = std::iter::from_fn(|| session.poll_output()).count();
    session.handle_frame(stead_protocol::codec::Frame::Control(
        ControlFrame::Welcome { device_id: None },
    ));
    let sent: Vec<_> = std::iter::from_fn(|| session.poll_output())
        .filter_map(|out| match out {
            stead_protocol::client::Output::Send(stead_protocol::codec::Frame::Control(
                ControlFrame::Request(req),
            )) => Some(req.body),
            _ => None,
        })
        .collect();
    assert!(
        sent.is_empty(),
        "expected no stale view requests, got {sent:?}"
    );
}

#[test]
fn a_settings_status_says_what_is_wrong_and_where() {
    let status = SettingsStatus {
        file: "/home/me/.config/stead/steady.toml".to_owned(),
        line: Some(3),
        message: "unknown variant `loud`".to_owned(),
    };
    let golden = json!({
        "file": "/home/me/.config/stead/steady.toml",
        "line": 3,
        "message": "unknown variant `loud`",
    });
    assert_eq!(serde_json::to_value(&status).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<SettingsStatus>(golden).unwrap(),
        status
    );
    let nowhere = json!({ "file": "/f", "message": "it can't be read" });
    let status: SettingsStatus = serde_json::from_value(nowhere.clone()).unwrap();
    assert_eq!(status.line, None);
    assert_eq!(serde_json::to_value(&status).unwrap(), nowhere);
}

#[test]
fn a_response_carries_the_request_id_and_a_typed_error() {
    for (code, name) in [
        (
            ErrorCode::MissingClientRequestId,
            "missing_client_request_id",
        ),
        (ErrorCode::UnknownRequest, "unknown_request"),
        (ErrorCode::RequestTooLarge, "request_too_large"),
    ] {
        assert_golden(
            ControlFrame::Response(Response {
                id: 9,
                outcome: Outcome::Error(RequestError::new(code, "why")),
            }),
            json!({
                "type": "response",
                "id": 9,
                "error": { "code": name, "message": "why" },
            }),
        );
    }
}

#[test]
fn steady_stop_and_close_frame_wire_shapes() {
    assert_request(
        RequestBody::SteadyStop { all: false },
        true,
        json!({ "type": "steady_stop" }),
    );
    assert_request(
        RequestBody::SteadyStop { all: true },
        true,
        json!({ "type": "steady_stop", "all": true }),
    );
    assert_result(
        ResponseBody::SteadyStopping,
        json!({ "type": "steady_stopping" }),
    );
    assert_golden(
        ControlFrame::Close {
            reason: CloseReason::StoppedOnRequest,
        },
        json!({ "type": "close", "reason": "stopped_on_request" }),
    );
    // An unknown close reason from a newer Steady decodes as Unsupported.
    let unknown: ControlFrame =
        serde_json::from_value(json!({ "type": "close", "reason": "maintenance" })).unwrap();
    assert_eq!(
        unknown,
        ControlFrame::Close {
            reason: CloseReason::Unsupported,
        }
    );
}
