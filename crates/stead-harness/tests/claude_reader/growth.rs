//! The growth check.

use serde_json::json;
use stead_harness::event::{Anchor, NativeSessionId};
use stead_harness::reader::{GrowthCheck, ReaderError};

use crate::home::{Home, SESSION, prompt, sidechain, text, tool_use};

fn grown(home: &Home, after: &str) -> Result<bool, ReaderError> {
    home.reader()
        .has_grown(&NativeSessionId::new(SESSION), &Anchor::claude_uuid(after))
}

#[test]
fn a_session_has_grown_past_every_anchor_but_its_last() {
    let home = Home::new();
    home.session(
        SESSION,
        &[prompt("u1", 0, "Hi"), text("a1", 1, "msg_1", "Hello")],
    );
    assert!(grown(&home, "u1").unwrap());
    assert!(!grown(&home, "a1").unwrap());
}

#[test]
fn bookkeeping_after_the_anchor_is_not_growth() {
    let home = Home::new();
    let mut meta = prompt("m1", 3, "<system-reminder>x</system-reminder>");
    meta["isMeta"] = json!(true);
    home.session(
        SESSION,
        &[
            text("a1", 1, "msg_1", "Hello"),
            json!({"type": "system", "subtype": "stop_hook_summary", "uuid": "h1", "timestamp": crate::home::at(2)}),
            meta,
            json!({"type": "custom-title", "customTitle": "Renamed", "sessionId": SESSION}),
        ],
    );
    assert!(!grown(&home, "a1").unwrap());
    let path = home.transcript(SESSION);
    home.append(&path, &format!("{}\n", prompt("u2", 10, "More")));
    assert!(grown(&home, "a1").unwrap());
}

#[test]
fn it_finds_an_anchor_far_from_the_end() {
    let home = Home::new();
    let long = "x".repeat(300_000);
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Hi"),
            text("a1", 1, "msg_1", &long),
            json!({"type": "api-request-blob", "message": long}),
        ],
    );
    assert!(grown(&home, "u1").unwrap());
    assert!(!grown(&home, "a1").unwrap());
}

#[test]
fn an_anchor_cut_off_the_file_is_an_error() {
    let home = Home::new();
    home.session(SESSION, &[prompt("u1", 0, "Hi")]);
    assert!(matches!(
        grown(&home, "a1"),
        Err(ReaderError::AnchorNotFound(_))
    ));
}

#[test]
fn a_subagent_writing_after_the_anchor_is_growth() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            tool_use("a1", 1, "toolu_bg", "Agent", json!({})),
            text("a2", 3, "msg_2", "Started."),
        ],
    );
    let meta = json!({"toolUseId": "toolu_bg"});
    let first = sidechain("abc", text("s1", 2, "msg_s", "Working"));
    home.subagent(None, "abc", &meta, std::slice::from_ref(&first));
    assert!(!grown(&home, "a2").unwrap());
    assert!(grown(&home, "a1").unwrap());
    let later = sidechain("abc", text("s2", 40, "msg_s2", "Finished"));
    home.subagent(None, "abc", &meta, &[first, later]);
    assert!(grown(&home, "a2").unwrap());
    // An anchor in the Subagent's transcript counts from there.
    assert!(!grown(&home, "s2").unwrap());
    assert!(grown(&home, "s1").unwrap());
}

#[test]
fn what_gives_no_event_in_a_subagent_is_not_growth() {
    let home = Home::new();
    home.session(SESSION, &[tool_use("a1", 1, "toolu_1", "Agent", json!({}))]);
    home.subagent(
        None,
        "abc",
        &json!({"toolUseId": "toolu_1"}),
        &[
            sidechain("abc", text("s1", 2, "msg_s", "Working")),
            sidechain("abc", prompt("s2", 3, "[Request interrupted by user]")),
        ],
    );
    assert_eq!(home.read(Some("s1")), []);
    assert!(!grown(&home, "s1").unwrap());
}
