//! The conformance fixtures in `fixtures/protocol/`, played in mirror image against
//! `stead-client`'s public API over an in-memory transport. `stead-protocol`'s
//! `tests/protocol_fixtures` plays them against the server session, and owns [`script`],
//! which describes the format.

#[path = "../../../stead-protocol/tests/protocol_fixtures/script.rs"]
mod script;

mod client;
mod transport;

use std::fs;
use std::path::{Path, PathBuf};

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/protocol")
}

/// Every `.jsonl` file under `dir`, recursively, in a stable order.
fn scripts_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap_or_else(|err| panic!("{}: {err}", dir.display())) {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(scripts_under(&path));
        } else if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            found.push(path);
        }
    }
    found.sort();
    found
}

fn play_against_the_client(text: &str) -> Result<(), String> {
    client::run(&script::parse(text)?)
}

#[test]
fn every_fixture_passes_against_the_client() {
    let dir = fixtures_dir();
    let scripts = scripts_under(&dir);
    assert!(!scripts.is_empty(), "no scripts under {}", dir.display());
    let failures: Vec<String> = scripts
        .iter()
        .filter_map(|path| {
            let name = path.strip_prefix(&dir).unwrap().display();
            let script = match script::parse(&fs::read_to_string(path).unwrap()) {
                Ok(script) => script,
                Err(err) => return Some(format!("{name}: {err}")),
            };
            if script.setup.skip_client_run.is_some() {
                return None;
            }
            client::run(&script)
                .err()
                .map(|err| format!("{name}: {err}"))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The fixtures spec #92 requires all play against the client too.
#[test]
fn the_client_run_skips_no_required_fixture() {
    let required: &[(&str, &[&str])] = &[
        (
            "auth",
            &[
                "local_auth_not_allowed",
                "device_valid_signature",
                "device_bad_signature",
                "device_revoked",
                "device_revokes_itself",
                "devices_and_codes",
                "pair_valid_code",
                "pair_expired_code",
                "pair_used_code",
                "pair_unknown_code",
                "pair_wrong_environment",
                "pair_revocation",
            ],
        ),
        (
            "version",
            &[
                "match",
                "major_mismatch",
                "build_mismatch",
                "build_mismatch_re_exec",
            ],
        ),
        ("dedupe", &["resend_after_reconnect", "expires_after_24h"]),
        (
            "resume",
            &[
                "within_range",
                "no_cursor",
                "epoch_mismatch",
                "cursor_ahead",
                "older_than_retention",
                "reconnect_mid_message",
                "no_duplicates",
            ],
        ),
        (
            "environment_index",
            &[
                "snapshot_then_changes",
                "resume_after_reconnect",
                "retention_expiry",
                "pruned_changes",
                "epoch_mismatch",
                "cursor_ahead",
            ],
        ),
        ("fold", &["patches", "rewind", "item_kinds"]),
        ("tail", &["snapshot", "page", "patches_outside_the_window"]),
        ("terminals", &["attach", "input", "resize", "detach"]),
        (
            "backpressure",
            &[
                "terminal_resync",
                "resync_in_place_of_an_attach_snapshot",
                "lagging_thread_log",
                "lagging_environment_index",
                "lagging_past_pruned_changes",
                "page_while_lagging",
            ],
        ),
    ];
    for (area, names) in required {
        for name in *names {
            let path = fixtures_dir().join(area).join(format!("{name}.jsonl"));
            let script = script::parse(&fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                script.setup.skip_client_run,
                None,
                "{} skips the client run",
                path.display()
            );
        }
    }
}

const SETUP: &str = r#"{"step":"setup","about":"a ping","server":{"environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"capabilities":[],"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f","listener":"local"}}
{"step":"server","frame":{"type":"server_hello","protocol_major":0,"build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","capabilities":[],"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"}}
{"step":"client","frame":{"type":"hello","protocol_major":0,"build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"capabilities":[],"client_kind":"stead","auth":{"type":"local"}}}
{"step":"server","frame":{"type":"welcome"}}
{"step":"client_event","event":{"type":"connected","environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV"}}
"#;

#[test]
fn the_runner_reports_a_frame_the_client_did_not_send() {
    let script = SETUP.to_owned()
        + r#"{"step":"action","action":{"type":"request","body":{"type":"ping"}}}
{"step":"client","frame":{"type":"request","id":2,"body":{"type":"ping"}}}"#;
    let err = play_against_the_client(&script).unwrap_err();
    assert!(
        err.starts_with("line 7: expected the client to send"),
        "{err}"
    );
}

#[test]
fn the_runner_reports_an_event_the_client_did_not_emit() {
    let script = SETUP.to_owned()
        + r#"{"step":"action","action":{"type":"request","body":{"type":"ping"}}}
{"step":"client","frame":{"type":"request","id":1,"body":{"type":"ping"}}}
{"step":"server","frame":{"type":"response","id":1,"result":{"type":"pong"}}}
{"step":"client_event","event":{"type":"response","request_id":2,"result":{"type":"pong"}}}"#;
    let err = play_against_the_client(&script).unwrap_err();
    assert!(err.starts_with("line 9: expected the event"), "{err}");
}

#[test]
fn the_runner_reports_a_client_frame_the_script_does_not_expect() {
    let script = SETUP.to_owned()
        + r#"{"step":"action","action":{"type":"request","body":{"type":"ping"}}}"#;
    let err = play_against_the_client(&script).unwrap_err();
    assert!(
        err.starts_with("after the last step, the client sent"),
        "{err}"
    );
}

#[test]
fn the_runner_reports_an_event_the_script_does_not_expect() {
    let script = SETUP.trim().rsplit_once('\n').unwrap().0;
    let err = play_against_the_client(script).unwrap_err();
    assert!(
        err.starts_with("after the last step, the client emitted"),
        "{err}"
    );
}
