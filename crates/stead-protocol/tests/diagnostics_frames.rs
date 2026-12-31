//! Golden JSON for `doctor`, `holders_list` and `holder_kill`.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use stead_protocol::diagnostics::{
    DoctorPaths, DoctorReport, DoctorSection, DoctorWarning, DoctorWarningKind, HolderInfo,
    HolderKind, HolderOwner, HolderSignal, HolderState, NotificationBackend,
    NotificationBackendState, ServicePlacement,
};
use stead_protocol::handshake::Build;
use stead_protocol::request::{ErrorCode, RequestBody, ResponseBody};
use stead_protocol::settings::SettingsStatus;
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::ThreadId;

#[track_caller]
fn assert_wire<T>(value: &T, golden: Value)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    assert_eq!(serde_json::to_value(value).unwrap(), golden);
    assert_eq!(&serde_json::from_value::<T>(golden).unwrap(), value);
}

#[test]
fn only_holder_kill_mutates() {
    assert!(!RequestBody::Doctor.mutates());
    assert_wire(&RequestBody::Doctor, json!({ "type": "doctor" }));
    assert!(!RequestBody::HoldersList.mutates());
    assert_wire(&RequestBody::HoldersList, json!({ "type": "holders_list" }));
    let kill = RequestBody::HolderKill {
        holder_id: "01h".to_owned(),
        signal: HolderSignal::Terminate,
    };
    assert!(kill.mutates());
    assert_wire(
        &kill,
        json!({ "type": "holder_kill", "holder_id": "01h", "signal": "terminate" }),
    );
    assert_wire(
        &ResponseBody::HolderKilled,
        json!({ "type": "holder_killed" }),
    );
    assert_wire(&ErrorCode::UnknownHolder, json!("unknown_holder"));
    assert_wire(&ErrorCode::HolderKillFailed, json!("holder_kill_failed"));
}

#[test]
fn a_doctor_report_leaves_out_what_does_not_apply() {
    let paths = DoctorPaths {
        runtime: "/run/stead".to_owned(),
        data: "/data/stead".to_owned(),
        state: "/state/stead".to_owned(),
        config: "/config/stead".to_owned(),
        socket: "/run/stead/steady.sock".to_owned(),
        database: "/data/stead/steady.db".to_owned(),
        settings: "/config/stead/steady.toml".to_owned(),
        log: "/state/stead/steady.log".to_owned(),
    };
    let report = DoctorReport {
        warnings: Vec::new(),
        build: Build {
            version: "1.2.3".to_owned(),
            git_sha: "abc".to_owned(),
        },
        paths,
        holder_count: 0,
        harnesses: Vec::new(),
        settings_error: None,
        notification_backends: Vec::new(),
        placement: ServicePlacement::Setsid,
        lingering: None,
        path: None,
        missing_from_path: Vec::new(),
        github_login: None,
        listener: None,
        web_push: None,
    };
    let paths_golden = json!({
        "runtime": "/run/stead",
        "data": "/data/stead",
        "state": "/state/stead",
        "config": "/config/stead",
        "socket": "/run/stead/steady.sock",
        "database": "/data/stead/steady.db",
        "settings": "/config/stead/steady.toml",
        "log": "/state/stead/steady.log",
    });
    assert_wire(
        &ResponseBody::Doctor {
            report: Box::new(report.clone()),
        },
        json!({
            "type": "doctor",
            "report": {
                "warnings": [],
                "build": { "version": "1.2.3", "git_sha": "abc" },
                "paths": paths_golden,
                "holder_count": 0,
                "harnesses": [],
                "notification_backends": [],
                "placement": { "type": "setsid" },
                "missing_from_path": [],
            },
        }),
    );

    let section = |line: &str| DoctorSection {
        lines: vec![line.to_owned()],
    };
    let backend = |name: &str, state| NotificationBackend {
        name: name.to_owned(),
        state,
    };
    let full = DoctorReport {
        warnings: vec![
            DoctorWarning {
                kind: DoctorWarningKind::LingeringOff,
                message: "lingering".to_owned(),
            },
            DoctorWarning {
                kind: DoctorWarningKind::SettingsRefused,
                message: "settings".to_owned(),
            },
            DoctorWarning {
                kind: DoctorWarningKind::GithubLoginMissing,
                message: "gh".to_owned(),
            },
        ],
        holder_count: 2,
        settings_error: Some(SettingsStatus {
            file: "/config/stead/steady.toml".to_owned(),
            line: Some(3),
            message: "bad".to_owned(),
        }),
        notification_backends: vec![
            backend("a", NotificationBackendState::Connecting),
            backend(
                "b",
                NotificationBackendState::Ready {
                    server: "mako 1".to_owned(),
                },
            ),
            backend(
                "c",
                NotificationBackendState::Unavailable {
                    reason: "no bus".to_owned(),
                },
            ),
        ],
        placement: ServicePlacement::Systemd {
            unit: "steady.service".to_owned(),
        },
        lingering: Some(false),
        path: Some("/usr/bin".to_owned()),
        missing_from_path: vec!["pi".to_owned()],
        github_login: Some(false),
        listener: Some(section("listening")),
        web_push: Some(section("pushing")),
        ..report
    };
    assert_wire(
        &full,
        json!({
            "warnings": [
                { "kind": "lingering_off", "message": "lingering" },
                { "kind": "settings_refused", "message": "settings" },
                { "kind": "github_login_missing", "message": "gh" },
            ],
            "build": { "version": "1.2.3", "git_sha": "abc" },
            "paths": paths_golden,
            "holder_count": 2,
            "harnesses": [],
            "settings_error": {
                "file": "/config/stead/steady.toml",
                "line": 3,
                "message": "bad",
            },
            "notification_backends": [
                { "name": "a", "state": { "type": "connecting" } },
                { "name": "b", "state": { "type": "ready", "server": "mako 1" } },
                { "name": "c", "state": { "type": "unavailable", "reason": "no bus" } },
            ],
            "placement": { "type": "systemd", "unit": "steady.service" },
            "lingering": false,
            "path": "/usr/bin",
            "missing_from_path": ["pi"],
            "github_login": false,
            "listener": { "lines": ["listening"] },
            "web_push": { "lines": ["pushing"] },
        }),
    );
}

#[test]
fn a_holders_list_says_what_each_holder_runs_for() {
    let holder = |id: &str, kind, owner, state| HolderInfo {
        id: id.to_owned(),
        kind,
        owner,
        child_pid: None,
        command: None,
        rss_bytes: None,
        state,
    };
    let thread = HolderInfo {
        child_pid: Some(42),
        command: Some("claude -p".to_owned()),
        rss_bytes: Some(4096),
        ..holder(
            "a",
            Some(HolderKind::Pipe),
            Some(HolderOwner::Thread {
                thread_id: ThreadId::new("t"),
            }),
            HolderState::Running,
        )
    };
    let terminal = holder(
        "b",
        Some(HolderKind::Pty),
        Some(HolderOwner::Terminal {
            terminal_id: TerminalId::new("u"),
        }),
        HolderState::Incompatible,
    );
    let one_shot = holder(
        "c",
        Some(HolderKind::Pipe),
        Some(HolderOwner::OneShot),
        HolderState::Spawning,
    );
    let orphan = holder("d", None, None, HolderState::Orphan);
    assert_wire(
        &ResponseBody::HoldersList {
            holders: vec![thread, terminal, one_shot, orphan],
        },
        json!({
            "type": "holders_list",
            "holders": [
                {
                    "id": "a",
                    "kind": "pipe",
                    "owner": { "type": "thread", "thread_id": "t" },
                    "child_pid": 42,
                    "command": "claude -p",
                    "rss_bytes": 4096,
                    "state": "running",
                },
                {
                    "id": "b",
                    "kind": "pty",
                    "owner": { "type": "terminal", "terminal_id": "u" },
                    "state": "incompatible",
                },
                {
                    "id": "c",
                    "kind": "pipe",
                    "owner": { "type": "one_shot" },
                    "state": "spawning",
                },
                { "id": "d", "state": "orphan" },
            ],
        }),
    );
}
