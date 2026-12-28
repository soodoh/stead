//! Golden JSON for `harness_list` and `profile_sign_in`.

use serde_json::json;
use stead_protocol::harness::{HarnessBinary, HarnessInfo, HarnessProfileInfo};
use stead_protocol::request::{ErrorCode, RequestBody, ResponseBody};
use stead_protocol::terminal::TerminalId;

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
                    },
                    HarnessProfileInfo {
                        slug: "work".to_owned(),
                        name: Some("Work".to_owned()),
                        configured: true,
                        enabled: false,
                        binary: found("/opt/claude", None, false),
                        instructions: None,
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
                    },
                    {
                        "slug": "work",
                        "name": "Work",
                        "configured": true,
                        "enabled": false,
                        "binary": { "type": "found", "path": "/opt/claude", "tested": false },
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
