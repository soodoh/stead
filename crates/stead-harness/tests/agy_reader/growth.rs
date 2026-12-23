//! The growth check before a Turn.

use std::fs::{self, File};
use std::io::Write;

use serde_json::json;
use stead_harness::reader::{FlagReason, GrowthCheck, ReaderError};
use stead_harness::{Anchor, NativeSessionId};

use crate::home::Home;
use crate::read::{FLAGGED, MAIN};

fn has_grown(home: &Home, conversation: &str, after: &str) -> Result<bool, ReaderError> {
    let session = NativeSessionId::new(conversation);
    home.reader()
        .has_grown(&session, &Anchor::agy_step_index(after))
}

#[test]
fn a_conversation_has_grown_once_it_holds_a_later_step() {
    let home = Home::pinned();
    assert!(!has_grown(&home, MAIN, "15").unwrap());
    assert!(has_grown(&home, MAIN, "14").unwrap());

    let mut file = File::options()
        .append(true)
        .open(home.transcript(MAIN))
        .unwrap();
    let next = json!({"step_index": 16, "type": "USER_INPUT", "content": "x".repeat(100_000)});
    write!(file, "{next}").unwrap();
    // The record isn't complete before its newline.
    assert!(!has_grown(&home, MAIN, "15").unwrap());
    writeln!(file).unwrap();
    assert!(has_grown(&home, MAIN, "15").unwrap());
    assert!(!has_grown(&home, MAIN, "16").unwrap());
}

#[test]
fn a_conversation_of_one_long_step_has_not_grown_past_it() {
    let home = Home::empty();
    let step = json!({"step_index": 0, "type": "USER_INPUT", "content": "x".repeat(100_000)});
    home.write_transcript(MAIN, &[step]);
    assert!(!has_grown(&home, MAIN, "0").unwrap());
}

#[test]
fn a_shortened_conversation_does_not_hold_the_anchor() {
    let home = Home::pinned();
    assert!(matches!(
        has_grown(&home, MAIN, "16"),
        Err(ReaderError::AnchorNotFound(_))
    ));
    fs::write(home.transcript(MAIN), "").unwrap();
    assert!(matches!(
        has_grown(&home, MAIN, "0"),
        Err(ReaderError::AnchorNotFound(_))
    ));
}

#[test]
fn a_flagged_conversation_has_no_growth_to_check() {
    let home = Home::pinned();
    assert!(matches!(
        has_grown(&home, FLAGGED, "0"),
        Err(ReaderError::Flagged(FlagReason::MissingTranscript))
    ));
}
