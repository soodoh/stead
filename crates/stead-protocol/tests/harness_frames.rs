//! Golden JSON for `harness_list` and `profile_sign_in`.

use serde_json::json;
use stead_protocol::Timestamp;
use stead_protocol::harness::{
    HarnessBinary, HarnessInfo, HarnessProfileInfo, ModelInfo, ModelListError, ModelListReason,
};
use stead_protocol::request::{ErrorCode, RequestBody, ResponseBody};
use stead_protocol::terminal::TerminalId;
use stead_protocol::thread_log::ThreadId;

#[test]
fn a_harness_list_tells_found_and_missing_binaries_apart() {
    let golden = json!({ "type": "harness_list" });
    assert!(!RequestBody::HarnessList.mutates());
    assert_eq!(
        serde_json::to_value(RequestBody::HarnessList).unwrap(),
        golden
    );
    assert_eq!(
        serde_json::from_value::<RequestBody>(golden).unwrap(),
        RequestBody::HarnessList
    );

    let found = |path: &str, version: Option<&str>, tested| HarnessBinary::Found {
        path: path.to_owned(),
        version: version.map(str::to_owned),
        tested,
    };
    let response = ResponseBody::HarnessList {
        harnesses: vec![
            HarnessInfo {
                id: "claude".to_owned(),
                name: "Claude Code".to_owned(),
                binary: found("/usr/bin/claude", Some("2.1.348"), true),
                tested_versions: Some("2.1.348".to_owned()),
                signs_in: true,
                profiles: vec![
                    HarnessProfileInfo {
                        slug: "claude".to_owned(),
                        name: None,
                        configured: false,
                        enabled: true,
                        binary: found("/usr/bin/claude", Some("2.1.348"), true),
                        instructions: Some("# Stead".to_owned()),
                        continuation_key: Some("claude:/home/me/.claude".to_owned()),
                        billing_account: Some("claude:/home/me/.claude".to_owned()),
                    },
                    HarnessProfileInfo {
                        slug: "work".to_owned(),
                        name: Some("Work".to_owned()),
                        configured: true,
                        enabled: false,
                        binary: found("/opt/claude", None, false),
                        instructions: None,
                        continuation_key: Some("claude:/work/.claude".to_owned()),
                        billing_account: Some("work-org".to_owned()),
                    },
                ],
            },
            HarnessInfo {
                id: "acp".to_owned(),
                name: "the ACP Harness".to_owned(),
                binary: HarnessBinary::Missing { looked_for: None },
                tested_versions: None,
                signs_in: false,
                profiles: vec![HarnessProfileInfo {
                    slug: "agent".to_owned(),
                    name: None,
                    configured: true,
                    enabled: true,
                    binary: HarnessBinary::Missing {
                        looked_for: Some("/opt/agent".to_owned()),
                    },
                    instructions: None,
                    continuation_key: None,
                    billing_account: None,
                }],
            },
        ],
    };
    let golden = json!({
        "type": "harness_list",
        "harnesses": [
            {
                "id": "claude",
                "name": "Claude Code",
                "binary": {
                    "type": "found",
                    "path": "/usr/bin/claude",
                    "version": "2.1.348",
                    "tested": true,
                },
                "tested_versions": "2.1.348",
                "signs_in": true,
                "profiles": [
                    {
                        "slug": "claude",
                        "configured": false,
                        "enabled": true,
                        "binary": {
                            "type": "found",
                            "path": "/usr/bin/claude",
                            "version": "2.1.348",
                            "tested": true,
                        },
                        "instructions": "# Stead",
                        "continuation_key": "claude:/home/me/.claude",
                        "billing_account": "claude:/home/me/.claude",
                    },
                    {
                        "slug": "work",
                        "name": "Work",
                        "configured": true,
                        "enabled": false,
                        "binary": { "type": "found", "path": "/opt/claude", "tested": false },
                        "continuation_key": "claude:/work/.claude",
                        "billing_account": "work-org",
                    },
                ],
            },
            {
                "id": "acp",
                "name": "the ACP Harness",
                "binary": { "type": "missing" },
                "signs_in": false,
                "profiles": [{
                    "slug": "agent",
                    "configured": true,
                    "enabled": true,
                    "binary": { "type": "missing", "looked_for": "/opt/agent" },
                }],
            },
        ],
    });
    assert_eq!(serde_json::to_value(&response).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ResponseBody>(golden).unwrap(),
        response
    );
}

#[test]
fn a_profile_sign_in_is_a_mutating_request_that_names_a_profile() {
    let request = RequestBody::ProfileSignIn {
        profile: "work".to_owned(),
    };
    let golden = json!({ "type": "profile_sign_in", "profile": "work" });
    assert!(request.mutates());
    assert_eq!(serde_json::to_value(&request).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<RequestBody>(golden).unwrap(),
        request
    );

    let started = ResponseBody::ProfileSignInStarted {
        terminal_id: TerminalId::new("01KCRT0000TERM000000000001"),
    };
    let golden = json!({
        "type": "profile_sign_in_started",
        "terminal_id": "01KCRT0000TERM000000000001",
    });
    assert_eq!(serde_json::to_value(&started).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ResponseBody>(golden).unwrap(),
        started
    );
    assert_eq!(
        serde_json::to_value(ErrorCode::SignInUnsupported).unwrap(),
        json!("sign_in_unsupported")
    );
}

#[test]
fn a_model_list_carries_models_flags_read_time_and_failure_reason() {
    let basic = RequestBody::ModelList {
        profile: "claude".to_owned(),
        refresh: false,
        thread_id: None,
    };
    let basic_json = json!({ "type": "model_list", "profile": "claude" });
    assert!(!basic.mutates());
    assert_eq!(serde_json::to_value(&basic).unwrap(), basic_json);
    assert_eq!(
        serde_json::from_value::<RequestBody>(basic_json).unwrap(),
        basic
    );

    let with_options = RequestBody::ModelList {
        profile: "claude".to_owned(),
        refresh: true,
        thread_id: Some(ThreadId::new("01HF7YAT00TESTTHREAD000000")),
    };
    let with_options_json = json!({
        "type": "model_list",
        "profile": "claude",
        "refresh": true,
        "thread_id": "01HF7YAT00TESTTHREAD000000",
    });
    assert!(!with_options.mutates());
    assert_eq!(
        serde_json::to_value(&with_options).unwrap(),
        with_options_json
    );
    assert_eq!(
        serde_json::from_value::<RequestBody>(with_options_json).unwrap(),
        with_options
    );

    let read_at: Timestamp = "2026-01-01T00:00:00.000Z".parse().unwrap();
    let response = ResponseBody::ModelList {
        profile: "claude".to_owned(),
        models: vec![
            ModelInfo {
                id: "opus".to_owned(),
                name: "Opus".to_owned(),
                description: Some("Opus 5.5".to_owned()),
                effort_levels: Some(vec![
                    "low".to_owned(),
                    "medium".to_owned(),
                    "high".to_owned(),
                ]),
                default_effort: Some("medium".to_owned()),
                hidden: false,
                favorite: true,
                custom: false,
            },
            ModelInfo {
                id: "custom-model".to_owned(),
                name: "custom-model".to_owned(),
                description: None,
                effort_levels: None,
                default_effort: None,
                hidden: true,
                favorite: false,
                custom: true,
            },
        ],
        default_model: Some("opus".to_owned()),
        read_at: Some(read_at),
        error: Some(Box::new(ModelListError {
            reason: ModelListReason::TimedOut,
            message: "reading models from Claude Code timed out".to_owned(),
        })),
    };
    let golden = json!({
        "type": "model_list",
        "profile": "claude",
        "models": [
            {
                "id": "opus",
                "name": "Opus",
                "description": "Opus 5.5",
                "effort_levels": ["low", "medium", "high"],
                "default_effort": "medium",
                "hidden": false,
                "favorite": true,
                "custom": false,
            },
            {
                "id": "custom-model",
                "name": "custom-model",
                "hidden": true,
                "favorite": false,
                "custom": true,
            },
        ],
        "default_model": "opus",
        "read_at": "2026-01-01T00:00:00.000Z",
        "error": {
            "reason": "timed_out",
            "message": "reading models from Claude Code timed out",
        },
    });
    assert_eq!(serde_json::to_value(&response).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ResponseBody>(golden).unwrap(),
        response
    );

    let empty = ResponseBody::ModelList {
        profile: "codex".to_owned(),
        models: Vec::new(),
        default_model: None,
        read_at: None,
        error: Some(Box::new(ModelListError {
            reason: ModelListReason::NoSessionYet,
            message: "no session of this profile has reported its models yet".to_owned(),
        })),
    };
    let empty_golden = json!({
        "type": "model_list",
        "profile": "codex",
        "models": [],
        "error": {
            "reason": "no_session_yet",
            "message": "no session of this profile has reported its models yet",
        },
    });
    assert_eq!(serde_json::to_value(&empty).unwrap(), empty_golden);
    assert_eq!(
        serde_json::from_value::<ResponseBody>(empty_golden).unwrap(),
        empty
    );

    let stale = ResponseBody::ModelList {
        profile: "codex".to_owned(),
        models: vec![ModelInfo {
            id: "alpha".to_owned(),
            name: "Alpha".to_owned(),
            description: None,
            effort_levels: None,
            default_effort: None,
            hidden: false,
            favorite: false,
            custom: false,
        }],
        default_model: Some("alpha".to_owned()),
        read_at: Some(read_at),
        error: Some(Box::new(ModelListError {
            reason: ModelListReason::Stale,
            message: "settings changed since the last session".to_owned(),
        })),
    };
    let stale_golden = json!({
        "type": "model_list",
        "profile": "codex",
        "models": [
            {
                "id": "alpha",
                "name": "Alpha",
                "hidden": false,
                "favorite": false,
                "custom": false,
            },
        ],
        "default_model": "alpha",
        "read_at": "2026-01-01T00:00:00.000Z",
        "error": {
            "reason": "stale",
            "message": "settings changed since the last session",
        },
    });
    assert_eq!(serde_json::to_value(&stale).unwrap(), stale_golden);
    assert_eq!(
        serde_json::from_value::<ResponseBody>(stale_golden).unwrap(),
        stale
    );
}
