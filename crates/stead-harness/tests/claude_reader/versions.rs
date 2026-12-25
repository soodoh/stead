//! Sessions that an unsupported version wrote, or a part of, are never read.

use serde_json::{Value, json};
use stead_harness::event::{Anchor, NativeSessionId};
use stead_harness::reader::{FlagReason, GrowthCheck, ReaderError, SessionReader};

use crate::home::{
    Home, SESSION, after, agent_session, meta, outline, prompt, subagent_record, text, tool_use,
    written_by,
};
use crate::session_checks::{check_growth, check_home};

const OLD: &str = "2.1.345";

/// Two Turns of a session that a rewind took the first of back, with a Subagent.
struct Session {
    records: Vec<Value>,
    subagent: Vec<Value>,
}

impl Session {
    fn new() -> Self {
        Self {
            records: vec![
                after(None, prompt("u1", 0, "One")),
                after(Some("u1"), text("a1", 1, "msg_1", "First")),
                after(None, prompt("u2", 2, "Two")),
                after(Some("u2"), tool_use("a2", 3, "toolu_1", "Agent", json!({}))),
            ],
            subagent: vec![
                subagent_record("abc", prompt("s1", 4, "Look")),
                subagent_record("abc", text("s2", 5, "msg_s", "Found")),
            ],
        }
    }

    fn write(&self, home: &Home) {
        home.session(SESSION, &self.records);
        let meta = json!({"toolUseId": "toolu_1"});
        home.subagent(None, "abc", &meta, &self.subagent);
    }
}

fn is_unsupported(flagged: Option<&FlagReason>) -> bool {
    matches!(flagged, Some(FlagReason::Unsupported { .. }))
}

/// Checks that neither the session nor its Subagent is read, and that discovery says why.
fn assert_unsupported(session: &Session) {
    let home = Home::new();
    session.write(&home);
    let reader = home.reader();
    let listed = reader.discover().unwrap();
    assert_eq!(listed.len(), 2);
    for listed in listed {
        assert!(is_unsupported(listed.flagged.as_ref()), "{listed:?}");
    }
    for (id, first) in [(SESSION.to_owned(), "u1"), (agent_session("abc"), "s1")] {
        let id = NativeSessionId::new(id);
        let read = reader.read(&id, None);
        let Err(ReaderError::Flagged(reason)) = read else {
            panic!("{id}: {read:?}");
        };
        assert!(is_unsupported(Some(&reason)), "{reason:?}");
        let grown = reader.has_grown(&id, &Anchor::claude_uuid(first));
        assert!(
            matches!(&grown, Err(ReaderError::Flagged(reason)) if is_unsupported(Some(reason))),
            "{id}: {grown:?}"
        );
    }
}

#[test]
fn a_session_of_supported_versions_is_read() {
    let home = Home::new();
    let mut session = Session::new();
    session.records[2] = written_by("2.1.346", session.records[2].take());
    session.records[3] = written_by("2.2.0", session.records[3].take());
    session.write(&home);
    let listed = home.reader().discover().unwrap();
    assert!(listed.iter().all(|listed| listed.flagged.is_none()));
    assert_eq!(home.read(None).len(), 4);
    check_home(&home.reader());
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
}

#[test]
fn a_session_with_any_record_of_an_older_version_is_unsupported() {
    // The first two records were taken back by a rewind.
    for place in 0..4 {
        let mut session = Session::new();
        session.records[place] = written_by(OLD, session.records[place].take());
        assert_unsupported(&session);
    }
    let mut session = Session::new();
    for records in [&mut session.records, &mut session.subagent] {
        for record in records {
            *record = written_by("2.1.100", record.take());
        }
    }
    assert_unsupported(&session);
}

#[test]
fn a_session_whose_subagent_an_older_version_ran_is_unsupported() {
    let mut session = Session::new();
    session.subagent[1] = written_by(OLD, session.subagent[1].take());
    assert_unsupported(&session);
}

#[test]
fn a_fork_that_copied_records_of_an_older_version_is_unsupported() {
    let mut session = Session::new();
    for record in &mut session.records[..2] {
        record["version"] = json!("2.1.300");
        record["forkedFrom"] = json!({"sessionId": "other", "messageUuid": record["uuid"]});
    }
    assert_unsupported(&session);
}

#[test]
fn a_session_that_holds_its_subagents_records_is_unsupported() {
    let mut session = Session::new();
    let mut inline = subagent_record("old", after(Some("a2"), prompt("s9", 4, "A task")));
    inline.as_object_mut().unwrap().remove("version");
    session.records.push(inline);
    assert_unsupported(&session);
}

#[test]
fn a_session_that_names_no_version_is_read() {
    let home = Home::new();
    let mut session = Session::new();
    for record in session.records.iter_mut().chain(&mut session.subagent) {
        record.as_object_mut().unwrap().remove("version");
    }
    // What is no version, or not the record's, says nothing.
    session.records[0]["version"] = json!("unknown");
    session.records[1]["message"]["version"] = json!("1.0.0");
    session.write(&home);
    let listed = home.reader().discover().unwrap();
    assert!(listed.iter().all(|listed| listed.flagged.is_none()));
    assert_eq!(
        outline(&home.read(None))[..2],
        ["turn_started @u2", "user Two @u2"]
    );
    check_home(&home.reader());
    check_growth(&home.reader(), &NativeSessionId::new(SESSION));
}

#[test]
fn a_session_that_an_older_version_goes_on_with_is_no_longer_read() {
    let home = Home::new();
    let reader = home.reader();
    let id = NativeSessionId::new(SESSION);
    let mut records = vec![prompt("u1", 0, "Hi")];
    home.session(SESSION, &records);
    assert!(reader.read(&id, None).is_ok());
    // Even a bookkeeping record written by an older version flags it.
    records.push(written_by(
        OLD,
        meta("m1", 1, "<system-reminder>x</system-reminder>"),
    ));
    home.session(SESSION, &records);
    let anchor = Anchor::claude_uuid("u1");
    for failed in [
        reader.read(&id, None).map(|_| ()),
        reader.has_grown(&id, &anchor).map(|_| ()),
    ] {
        assert!(matches!(failed, Err(ReaderError::Flagged(_))), "{failed:?}");
    }
    records.push(written_by(OLD, text("a1", 2, "msg_1", "Hello")));
    home.session(SESSION, &records);
    for failed in [
        reader.read(&id, None).map(|_| ()),
        reader.has_grown(&id, &anchor).map(|_| ()),
    ] {
        assert!(matches!(failed, Err(ReaderError::Flagged(_))), "{failed:?}");
    }
}
