//! Migration discovery and attribution.

use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

use serde_json::{Value, json};
use stead_harness::event::{Anchor, NativeSessionId, SubagentScope};
use stead_harness::reader::{DiscoveredSession, FlagReason, ForkOrigin, ParentLink, SessionReader};
use stead_harness::time::Timestamp;

use crate::home::{
    Home, SESSION, after, age, agent_result, agent_session, millis, outline, prompt,
    subagent_record, summary, text, tool_use,
};

const FORK: &str = "33333333-3333-4333-8333-333333333333";

fn discover(home: &Home) -> Vec<DiscoveredSession> {
    let mut sessions = home.reader().discover().unwrap();
    sessions.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    sessions
}

fn title(record_type: &str, field: &str, title: &str) -> Value {
    json!({"type": record_type, field: title, "sessionId": SESSION})
}

#[test]
fn a_session_is_described_with_its_cwd_title_and_times() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            prompt("u1", 0, "Hi"),
            title("ai-title", "aiTitle", "Greeting"),
            text("a1", 7, "msg_1", "Hello"),
        ],
    );
    let expected = DiscoveredSession {
        cwd: Some(PathBuf::from("/work")),
        title: Some("Greeting".to_owned()),
        created_at: Some(Timestamp(millis(0))),
        updated_at: Some(Timestamp(millis(7))),
        ..DiscoveredSession::new(NativeSessionId::new(SESSION))
    };
    assert_eq!(discover(&home), [expected]);
}

#[test]
fn the_users_title_wins_over_the_generated_one() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            title("custom-title", "customTitle", "First name"),
            title("custom-title", "customTitle", "My name for it"),
            title("ai-title", "aiTitle", "Generated"),
        ],
    );
    assert_eq!(discover(&home)[0].title.as_deref(), Some("My name for it"));
    // A rename that Claude kept beside the transcript.
    let dir = home.project().join(SESSION);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("custom-title.json"),
        r#"{"customTitle":"Renamed since","by":"user"}"#,
    )
    .unwrap();
    assert_eq!(discover(&home)[0].title.as_deref(), Some("Renamed since"));
}

#[test]
fn a_fork_records_the_session_and_item_it_was_forked_from() {
    let home = Home::new();
    home.session(
        SESSION,
        &[prompt("u1", 0, "Hi"), text("a1", 1, "msg_1", "Hello")],
    );
    let copied = |mut record: Value, uuid: &str| {
        record["forkedFrom"] = json!({"sessionId": SESSION, "messageUuid": uuid});
        record
    };
    home.session(
        FORK,
        &[
            copied(prompt("u1", 0, "Hi"), "u1"),
            copied(text("a1", 1, "msg_1", "Hello"), "a1"),
            // Copied too, but it is no item of the conversation.
            copied(
                json!({"type": "attachment", "uuid": "x1", "attachment": {"type": "date"}}),
                "x1",
            ),
            prompt("u2", 5, "Another way"),
        ],
    );
    let fork = discover(&home)
        .into_iter()
        .find(|session| session.session_id.as_str() == FORK)
        .unwrap();
    assert_eq!(
        fork.fork,
        Some(ForkOrigin {
            session_id: NativeSessionId::new(SESSION),
            at: Some(Anchor::claude_uuid("a1")),
        })
    );
    // It started with what it added, not when the session it copied did.
    assert_eq!(fork.created_at, Some(Timestamp(millis(5))));
    // Reading the Fork from its fork point gives only what it added.
    let added = home
        .reader()
        .read(&fork.session_id, fork.fork.unwrap().at.as_ref())
        .unwrap();
    assert_eq!(
        outline(&added),
        ["turn_started @u2", "user Another way @u2"]
    );
}

#[test]
fn a_fork_that_was_rewound_was_forked_from_the_last_item_it_kept() {
    let home = Home::new();
    let copied = |mut record: Value| {
        record["forkedFrom"] = json!({"sessionId": SESSION, "messageUuid": record["uuid"]});
        record
    };
    let mut records = vec![
        copied(after(None, prompt("u1", 0, "One"))),
        copied(after(Some("u1"), text("a1", 1, "msg_1", "First"))),
        copied(after(Some("a1"), prompt("u2", 2, "Two"))),
        copied(after(Some("u2"), text("a2", 3, "msg_2", "Second"))),
    ];
    let forked_at = |records: &[Value]| {
        home.session(FORK, records);
        discover(&home).pop().unwrap().fork.unwrap().at
    };
    assert_eq!(forked_at(&records), Some(Anchor::claude_uuid("a2")));
    records.push(after(Some("a1"), prompt("u3", 9, "Three")));
    assert_eq!(forked_at(&records), Some(Anchor::claude_uuid("a1")));
    assert_eq!(
        outline(&home.read_of(FORK, Some("a1"))),
        ["turn_started @u3", "user Three @u3"]
    );
    // Rewound to before everything it copied.
    records.push(after(None, prompt("u4", 10, "Four")));
    assert_eq!(forked_at(&records), None);
}

#[test]
fn subagents_are_sessions_linked_to_the_one_that_started_them() {
    let home = Home::new();
    home.session(SESSION, &[prompt("u1", 0, "Go")]);
    home.subagent(
        None,
        "abc",
        &json!({"toolUseId": "toolu_1", "description": "Reviews it"}),
        &[
            subagent_record("abc", text("s1", 2, "msg_s", "Fine")),
            subagent_record("abc", tool_use("s1b", 2, "toolu_2", "Agent", json!({}))),
        ],
    );
    home.subagent(
        None,
        "def",
        &json!({"toolUseId": "toolu_2", "parentAgentId": "abc"}),
        &[subagent_record("def", text("s2", 3, "msg_t", "Nested"))],
    );
    home.subagent(
        Some("wf_1"),
        "ghi",
        &json!({"agentType": "workflow-subagent"}),
        &[subagent_record("ghi", text("s3", 4, "msg_u", "Step"))],
    );
    let sessions = discover(&home);
    let id = |agent: &str| NativeSessionId::new(format!("{SESSION}/agent-{agent}"));
    let link = |session: NativeSessionId, scope: &str| {
        Some(ParentLink {
            session_id: session,
            subagent: Some(SubagentScope::new(scope)),
        })
    };
    let root = NativeSessionId::new(SESSION);
    let links: Vec<_> = sessions
        .iter()
        .map(|session| (session.session_id.clone(), session.parent.clone()))
        .collect();
    assert_eq!(
        links,
        [
            (root.clone(), None),
            (id("abc"), link(root.clone(), "toolu_1")),
            (id("def"), link(id("abc"), "toolu_2")),
            (id("ghi"), link(root, "agent-ghi")),
        ]
    );
    assert_eq!(sessions[1].title.as_deref(), Some("Reviews it"));
    assert_eq!(sessions[1].cwd, Some(PathBuf::from("/work")));
    // Each session holds its own conversation, and tells of the Subagents it started.
    assert_eq!(
        outline(&home.read_of(&agent_session("abc"), None)),
        [
            "[toolu_1] text Fine @s1",
            "[toolu_1] call toolu_2 @s1b",
            "[toolu_1] spawned toolu_2 @s1b",
        ]
    );
    assert_eq!(
        outline(&home.read_of(&agent_session("def"), None)),
        ["[toolu_2] text Nested @s2"]
    );
}

#[test]
fn a_transcript_that_cannot_be_decoded_is_flagged_without_hiding_the_others() {
    let home = Home::new();
    home.session(SESSION, &[prompt("u1", 0, "Hi")]);
    let broken = home.transcript(FORK);
    fs::write(&broken, "not json\n{also not\n").unwrap();
    age(&broken);
    let sessions = discover(&home);
    assert_eq!(sessions[0].flagged, None);
    assert!(matches!(
        sessions[1].flagged,
        Some(FlagReason::Undecodable { .. })
    ));
}

#[test]
fn a_transcript_changed_just_now_is_being_written() {
    let home = Home::new();
    home.session(SESSION, &[prompt("u1", 0, "Hi")]);
    assert!(!discover(&home)[0].being_written);
    fs::File::options()
        .write(true)
        .open(home.transcript(SESSION))
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    assert!(discover(&home)[0].being_written);
}

#[cfg(unix)]
#[test]
fn a_running_claude_that_is_busy_is_writing_its_session() {
    let home = Home::new();
    home.session(SESSION, &[prompt("u1", 0, "Hi")]);
    let sessions = home.path().join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let pid = std::process::id();
    let live = |status: &str, start: &Value| {
        let entry = json!({"pid": pid, "sessionId": SESSION, "status": status, "procStart": start});
        fs::write(sessions.join(format!("{pid}.json")), entry.to_string()).unwrap();
        discover(&home)[0].being_written
    };
    assert!(live("busy", &Value::Null));
    // Waiting for an approval is in the middle of a Turn.
    assert!(live("waiting", &Value::Null));
    assert!(!live("idle", &Value::Null));
    if cfg!(target_os = "linux") {
        // Another process took the pid of a Claude that is gone.
        assert!(!live("busy", &json!("1")));
    }
    // A process that has ended.
    let gone = json!({"pid": i32::MAX, "sessionId": SESSION, "status": "busy"});
    fs::write(sessions.join(format!("{pid}.json")), gone.to_string()).unwrap();
    assert!(!discover(&home)[0].being_written);
}

#[test]
fn reading_and_discovering_change_nothing_in_the_home() {
    let home = Home::new();
    home.session(
        SESSION,
        &[prompt("u1", 0, "Hi"), text("a1", 1, "msg_1", "Hello")],
    );
    home.subagent(
        None,
        "abc",
        &json!({"toolUseId": "toolu_1"}),
        &[subagent_record("abc", text("s1", 2, "msg_s", "Fine"))],
    );
    let before = snapshot(home.path().to_path_buf());
    home.reader().discover().unwrap();
    home.read(None);
    home.read(Some("u1"));
    assert_eq!(snapshot(home.path().to_path_buf()), before);
}

/// Every file under `dir`, with its contents and when it was changed.
fn snapshot(dir: PathBuf) -> Vec<(PathBuf, Vec<u8>, SystemTime)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(snapshot(path));
        } else {
            let modified = fs::metadata(&path).unwrap().modified().unwrap();
            files.push((path.clone(), fs::read(&path).unwrap(), modified));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    files
}

#[cfg(unix)]
#[test]
fn subagents_that_cannot_be_listed_flag_their_session_alone() {
    let home = Home::new();
    home.session(SESSION, &[prompt("u1", 0, "Hi")]);
    home.session(FORK, &[prompt("u2", 1, "Hi")]);
    let dir = home.project().join(SESSION);
    fs::create_dir_all(&dir).unwrap();
    // A link to itself cannot be followed.
    std::os::unix::fs::symlink("subagents", dir.join("subagents")).unwrap();
    let sessions = discover(&home);
    assert!(matches!(
        sessions[0].flagged,
        Some(FlagReason::Undecodable { .. })
    ));
    assert_eq!(sessions[1].flagged, None);
}

#[test]
fn a_subagent_of_a_call_that_was_rewound_is_not_listed() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            after(None, prompt("u1", 0, "One")),
            after(Some("u1"), tool_use("a1", 1, "toolu_1", "Agent", json!({}))),
            after(None, prompt("u2", 5, "Again")),
        ],
    );
    home.subagent(
        None,
        "abc",
        &json!({"toolUseId": "toolu_1"}),
        &[subagent_record("abc", text("s1", 2, "msg_s", "Fine"))],
    );
    assert_eq!(discover(&home).len(), 1);
}

#[test]
fn a_subagent_from_before_a_compaction_is_still_listed() {
    let home = Home::new();
    home.session(
        SESSION,
        &[
            after(None, prompt("u1", 0, "One")),
            after(Some("u1"), tool_use("a1", 1, "toolu_1", "Agent", json!({}))),
            after(Some("a1"), agent_result("r1", 3, "toolu_1", "abc")),
            // Older versions wrote no boundary before the summary.
            after(None, summary("m1", 5, "What was said")),
            after(Some("m1"), prompt("u2", 6, "Go on")),
        ],
    );
    home.subagent(
        None,
        "abc",
        &json!(null),
        &[subagent_record("abc", text("s1", 2, "msg_s", "Fine"))],
    );
    assert_eq!(discover(&home).len(), 2);
}

#[test]
fn a_subagent_whose_metadata_names_no_call_is_linked_by_its_call() {
    let home = Home::new();
    let mut records = vec![
        after(None, prompt("u1", 0, "One")),
        after(Some("u1"), tool_use("a1", 1, "toolu_1", "Agent", json!({}))),
        after(Some("a1"), agent_result("r1", 3, "toolu_1", "abc")),
    ];
    home.session(SESSION, &records);
    home.subagent(
        None,
        "abc",
        &json!(null),
        &[subagent_record("abc", text("s1", 2, "msg_s", "Fine"))],
    );
    let link = ParentLink {
        session_id: NativeSessionId::new(SESSION),
        subagent: Some(SubagentScope::new("toolu_1")),
    };
    assert_eq!(discover(&home)[1].parent, Some(link));
    // A rewind takes it back with its call.
    records.push(after(None, prompt("u2", 5, "Again")));
    home.session(SESSION, &records);
    assert_eq!(discover(&home).len(), 1);
}
