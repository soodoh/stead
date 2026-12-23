use serde_json::json;
use stead_harness::reader::{GrowthCheck, ReaderError};

use crate::home::{Home, anchor, answer, id, user};
use crate::session_checks::{check_growth, check_home};

fn custom(entry: &str, parent: &str) -> serde_json::Value {
    json!({
        "type": "custom",
        "customType": "stead",
        "data": {"rewoundTo": parent},
        "id": entry,
        "parentId": parent,
    })
}

#[test]
fn sessions_pass_the_checks_of_every_reader() {
    let home = Home::pinned();
    // pi's `/tree` went back to the first answer.
    home.write(
        "s",
        &[
            user("u1", None, "One"),
            answer("a1", "u1", "First"),
            user("u2", Some("a1"), "Two"),
            answer("a2", "u2", "Second"),
            user("u3", Some("a1"), "Three"),
            answer("a3", "u3", "Third"),
        ],
    );
    let reader = home.reader();
    check_home(&reader);
    for session in ["pi-tools", "pi-branched", "pi-fork", "s"] {
        check_growth(&reader, &id(session));
    }
}

#[test]
fn what_holds_nothing_of_the_conversation_does_not_make_a_session_grow() {
    let home = Home::empty();
    let path = home.write("s", &[user("u1", None, "One"), answer("a1", "u1", "First")]);
    let grown = || home.reader().has_grown(&id("s"), &anchor("a1")).unwrap();
    assert!(!grown());

    for entry in [
        json!({"type": "model_change", "id": "m1", "parentId": "a1"}),
        json!({"type": "usage", "id": "g1", "parentId": "m1"}),
        custom("c1", "g1"),
        json!({"type": "label", "id": "l1", "parentId": "c1", "targetId": "u1"}),
    ] {
        Home::append(&path, &format!("{entry}\n"));
        assert!(!grown(), "{entry}");
    }
    Home::append(&path, &user("u2", Some("l1"), "Two").to_string());
    assert!(!grown(), "its line isn't finished");
    Home::append(&path, "\n");
    assert!(grown());
}

#[test]
fn what_a_rewind_left_behind_does_not_make_a_session_grow() {
    let home = Home::empty();
    home.write(
        "s",
        &[
            user("u1", None, "One"),
            answer("a1", "u1", "First"),
            user("u2", Some("a1"), "Two"),
            answer("a2", "u2", "Second"),
            custom("c1", "a1"),
        ],
    );
    assert!(!home.reader().has_grown(&id("s"), &anchor("a1")).unwrap());
    assert!(!home.reader().has_grown(&id("s"), &anchor("a2")).unwrap());
    assert!(home.reader().has_grown(&id("s"), &anchor("u1")).unwrap());
}

#[test]
fn lines_longer_than_one_read_are_followed() {
    let home = Home::empty();
    let long = "x".repeat(100_000);
    home.write(
        "s",
        &[
            user("u1", None, "One"),
            answer("a1", "u1", &long),
            answer("a2", "a1", &long),
        ],
    );
    let has_grown = |entry: &str| home.reader().has_grown(&id("s"), &anchor(entry)).unwrap();
    assert!(has_grown("u1"));
    assert!(has_grown("a1"));
    assert!(!has_grown("a2"));
}

#[test]
fn a_truncated_session_does_not_hold_the_anchor() {
    let home = Home::empty();
    home.write("s", &[user("u1", None, "One")]);
    let grown = home.reader().has_grown(&id("s"), &anchor("a1"));
    assert!(
        matches!(grown, Err(ReaderError::AnchorNotFound(_))),
        "{grown:?}"
    );
    let grown = home.reader().has_grown(&id("nothing"), &anchor("u1"));
    assert!(
        matches!(grown, Err(ReaderError::SessionNotFound(_))),
        "{grown:?}"
    );
}
