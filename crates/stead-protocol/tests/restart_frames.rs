//! Golden JSON for `steady_restart`, with its response and errors.

use serde_json::json;
use stead_protocol::request::{ErrorCode, RequestBody, ResponseBody};

#[test]
fn steady_restart_names_the_steady_to_run_and_mutates() {
    let restart = RequestBody::SteadyRestart {
        path: "/opt/stead/bin/steady".to_owned(),
    };
    let golden = json!({ "type": "steady_restart", "path": "/opt/stead/bin/steady" });
    assert_eq!(serde_json::to_value(&restart).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<RequestBody>(golden).unwrap(),
        restart
    );
    assert!(restart.mutates());
}

#[test]
fn steady_restart_without_a_path_does_not_decode() {
    let error = serde_json::from_value::<RequestBody>(json!({ "type": "steady_restart" }));
    assert!(
        error
            .unwrap_err()
            .to_string()
            .contains("missing field `path`")
    );
}

#[test]
fn steady_restart_is_answered_by_the_new_steady_or_says_why_not() {
    assert_eq!(
        serde_json::to_value(ResponseBody::SteadyRestarted).unwrap(),
        json!({ "type": "steady_restarted" })
    );
    for (code, name) in [
        (ErrorCode::InvalidSteadyPath, "invalid_steady_path"),
        (ErrorCode::RestartFailed, "restart_failed"),
    ] {
        assert_eq!(serde_json::to_value(code).unwrap(), json!(name));
    }
}
