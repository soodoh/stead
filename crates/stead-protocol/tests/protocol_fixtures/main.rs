//! The conformance fixtures in `fixtures/protocol/`, played against the server session.
//!
//! [`script`] describes the format. The client run, which plays the same scripts in mirror
//! image against `stead-client`, lives in that crate's `tests/protocol_fixtures`.

mod script;
mod server;

use script::Step;
use serde_json::{Value, json};
use std::collections::BTreeSet;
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

fn play_against_the_server(text: &str) -> Result<(), String> {
    server::run(&script::parse(text)?)
}

#[test]
fn every_fixture_passes_against_the_server_session() {
    let dir = fixtures_dir();
    let scripts = scripts_under(&dir);
    assert!(!scripts.is_empty(), "no scripts under {}", dir.display());
    let failures: Vec<String> = scripts
        .iter()
        .filter_map(|path| {
            let name = path.strip_prefix(&dir).unwrap().display();
            let text = fs::read_to_string(path).unwrap();
            play_against_the_server(&text)
                .err()
                .map(|err| format!("{name}: {err}"))
        })
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The fixtures spec #92 requires, by area.
#[test]
fn the_required_fixtures_exist() {
    let required: &[(&str, &[&str])] = &[
        (
            "auth",
            &[
                "local_auth_not_allowed",
                "device_valid_signature",
                "device_bad_signature",
                "device_revoked",
                "device_nonce_reuse",
                "device_revokes_itself",
                "devices_and_codes",
                "pair_valid_code",
                "pair_expired_code",
                "pair_used_code",
                "pair_unknown_code",
                "pair_wrong_environment",
                "pair_max_attempts",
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
            "notifications",
            &["clicked", "clicked_without_the_capability"],
        ),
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
            assert!(path.is_file(), "{} is missing", path.display());
        }
    }
}

/// The wire tags of the variants of `name`, an enum in `src/request.rs` that serde tags in
/// `snake_case`. They are read from the source, so that a new variant is among them with no
/// list to add it to.
fn wire_tags(name: &str) -> BTreeSet<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/request.rs");
    let file = syn::parse_file(&fs::read_to_string(&path).unwrap())
        .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    let found = file.items.iter().find_map(|item| match item {
        syn::Item::Enum(found) if found.ident == name => Some(found),
        _ => None,
    });
    let found = found.unwrap_or_else(|| panic!("no enum {name} in {}", path.display()));
    let snake_case = |variant: &syn::Variant| {
        let mut tag = String::new();
        for letter in variant.ident.to_string().chars() {
            if letter.is_ascii_uppercase() && !tag.is_empty() {
                tag.push('_');
            }
            tag.push(letter.to_ascii_lowercase());
        }
        tag
    };
    found.variants.iter().map(snake_case).collect()
}

/// ADR 0011: a protocol change isn't done until both clients pass its fixtures. So every
/// request and response needs a script that the client runs play.
#[test]
fn every_request_and_response_has_a_client_played_fixture() {
    let mut requests = wire_tags("RequestBody");
    // What a request of an unknown kind decodes to: no client sends it.
    requests.remove("unsupported");
    let mut responses = wire_tags("ResponseBody");
    for path in scripts_under(&fixtures_dir()) {
        let script = script::parse(&fs::read_to_string(&path).unwrap())
            .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        if script.setup.skip_client_run.is_some() {
            continue;
        }
        for step in &script.steps {
            let (uncovered, tag) = match step {
                Step::Client { frame } if frame["type"] == "request" => {
                    (&mut requests, &frame["body"]["type"])
                }
                Step::Server { frame } if frame["type"] == "response" => {
                    (&mut responses, &frame["result"]["type"])
                }
                _ => continue,
            };
            if let Some(tag) = tag.as_str() {
                uncovered.remove(tag);
            }
        }
    }
    assert!(
        requests.is_empty() && responses.is_empty(),
        "no script that the client runs play has these requests {requests:?} or these \
         responses {responses:?}: add them to one under fixtures/protocol/ that doesn't set \
         setup.skip_client_run"
    );
}

/// A script that resumes a client 599 entries behind, more than the session reads from
/// its cursor source at once: the client still gets every entry, once and in order.
#[test]
fn a_long_resume_delivers_every_entry_once() {
    let header = r#"
{"step":"setup","about":"a long resume","server":{"environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"capabilities":[],"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f","listener":"local"},"thread_logs":[{"thread_id":"01KCRT0000THREAD0000000001","epoch":"01KCRT0000EP0CH00000000001","entries":ENTRIES}]}
{"step":"server","frame":{"type":"server_hello","protocol_major":0,"build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","capabilities":[],"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"}}
{"step":"client","frame":{"type":"hello","protocol_major":0,"build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"capabilities":[],"client_kind":"stead","auth":{"type":"local"}}}
{"step":"server","frame":{"type":"welcome"}}
{"step":"client","frame":{"type":"request","id":1,"body":{"type":"subscribe","subscription_id":1,"stream":{"type":"thread_log","thread_id":"01KCRT0000THREAD0000000001","cursor":{"epoch":"01KCRT0000EP0CH00000000001","seq":1}}}}}
{"step":"server","frame":{"type":"response","id":1,"result":{"type":"subscribed"}}}
"#;
    let entry = |seq: u64| {
        let body = if seq == 1 {
            json!({ "type": "create", "item": {
                "id": "01KCRT0000ITEM000000000001", "session_index": 0, "origin": "live",
                "type": "assistant_message", "text": "",
            }})
        } else {
            json!({ "type": "patch", "item_id": "01KCRT0000ITEM000000000001",
                "patch": { "type": "append_text", "text": format!("{seq} ") } })
        };
        json!({ "seq": seq, "timestamp": "2026-12-18T09:30:00.000Z", "body": body })
    };
    let entries: Vec<_> = (1..=600).map(entry).collect();
    let mut script = header.replace("ENTRIES", &Value::from(entries).to_string());
    for seq in 2..=600 {
        let frame = json!({ "step": "server", "frame": {
            "type": "thread_log_entry", "subscription_id": 1,
            "cursor": { "epoch": "01KCRT0000EP0CH00000000001", "seq": seq }, "entry": entry(seq),
        }});
        script.push_str(&format!("{frame}\n"));
    }
    play_against_the_server(&script).unwrap();
}

/// A script that brings a client back 599 index changes later, more than the session reads
/// from its cursor source at once: the client still gets every change, once and in order.
#[test]
fn a_long_index_resume_delivers_every_change_once() {
    let header = r#"
{"step":"setup","about":"a long index resume","server":{"environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"capabilities":[],"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f","listener":"local"},"environment_index":{"epoch":"01KCRT0000EP0CH00000000001","changes":CHANGES}}
{"step":"server","frame":{"type":"server_hello","protocol_major":0,"build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","capabilities":[],"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"}}
{"step":"client","frame":{"type":"hello","protocol_major":0,"build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"capabilities":[],"client_kind":"stead","auth":{"type":"local"}}}
{"step":"server","frame":{"type":"welcome"}}
{"step":"client","frame":{"type":"request","id":1,"body":{"type":"subscribe","subscription_id":1,"stream":{"type":"environment_index","cursor":{"epoch":"01KCRT0000EP0CH00000000001","seq":1}}}}}
{"step":"server","frame":{"type":"response","id":1,"result":{"type":"subscribed"}}}
"#;
    let change = |seq: u64| {
        json!({ "type": "upsert",
            "record": { "kind": "test_count", "key": "c1", "value": seq } })
    };
    let changes: Vec<_> = (1..=600).map(change).collect();
    let mut script = header.replace("CHANGES", &Value::from(changes).to_string());
    for seq in 2..=600 {
        let frame = json!({ "step": "server", "frame": {
            "type": "environment_index_change", "subscription_id": 1,
            "cursor": { "epoch": "01KCRT0000EP0CH00000000001", "seq": seq },
            "change": change(seq),
        }});
        script.push_str(&format!("{frame}\n"));
    }
    play_against_the_server(&script).unwrap();
}

/// A script whose server step expects `welcome` from a session that will say `rejected`,
/// so the runner must report it.
const DIVERGING: &str = r#"
{"step":"setup","about":"a client of another major","server":{"environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"capabilities":[],"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f","listener":"local"}}
{"step":"server","frame":{"type":"server_hello","protocol_major":0,"build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"environment_id":"01ARZ3NDEKTSV4RRFFQ69G5FAV","capabilities":[],"nonce":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f"}}
{"step":"client","frame":{"type":"hello","protocol_major":7,"build":{"version":"0.1.0","git_sha":"64e27120f2dfc4734c4b01a32f7f2ed8be3ed9be"},"capabilities":[],"client_kind":"stead","auth":{"type":"local"}}}
{"step":"server","frame":{"type":"welcome"}}
"#;

#[test]
fn the_runner_reports_a_frame_the_server_did_not_send() {
    let err = play_against_the_server(DIVERGING).unwrap_err();
    assert!(err.starts_with("line 4: expected Sent("), "{err}");
}

#[test]
fn the_runner_reports_a_server_frame_the_script_does_not_expect() {
    // Without its last step, the script leaves the rejection and the close unexpected.
    let truncated = DIVERGING.trim().rsplit_once('\n').unwrap().0;
    let err = play_against_the_server(truncated).unwrap_err();
    assert!(
        err.starts_with("after the last step, the server did Sent("),
        "{err}"
    );
}

#[test]
fn the_server_run_skips_client_events_and_actions() {
    let with_client_steps = DIVERGING.trim().rsplit_once('\n').unwrap().0.to_owned()
        + "\n"
        + r#"{"step":"client_event","event":{"type":"anything"}}"#
        + "\n"
        + r#"{"step":"action","action":{"type":"unsubscribe","subscription_id":1}}"#;
    let err = play_against_the_server(&with_client_steps).unwrap_err();
    assert!(err.starts_with("after the last step"), "{err}");
}
