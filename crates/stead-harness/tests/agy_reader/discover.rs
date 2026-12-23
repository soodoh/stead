//! Migration discovery.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;
use stead_harness::reader::{DiscoveredSession, FlagReason, ForkOrigin, ParentLink, SessionReader};
use stead_harness::{Anchor, NativeSessionId, SubagentScope, Timestamp};

use crate::home::{Home, touch};
use crate::read::{FLAGGED, FORK, MAIN, SUBAGENT};

fn find(home: &Home, conversation: &str) -> DiscoveredSession {
    let sessions = home.reader().discover().unwrap();
    let mut found = sessions
        .into_iter()
        .filter(|session| session.session_id.as_str() == conversation);
    let session = found.next().expect("discovery lists the conversation");
    assert_eq!(found.next(), None);
    session
}

#[test]
fn discovery_describes_every_conversation() {
    let project = Some(PathBuf::from("/home/user/project"));
    let mut main = DiscoveredSession::new(NativeSessionId::new(MAIN));
    main.cwd.clone_from(&project);
    main.title = Some("Test and Review Change".to_owned());
    main.created_at = Some(Timestamp(1_797_789_600_000));
    main.updated_at = Some(Timestamp(1_797_789_908_250));

    let mut subagent = DiscoveredSession::new(NativeSessionId::new(SUBAGENT));
    subagent.cwd.clone_from(&project);
    subagent.created_at = Some(Timestamp(1_797_789_609_000));
    subagent.updated_at = Some(Timestamp(1_797_789_630_500));
    subagent.parent = Some(ParentLink {
        session_id: NativeSessionId::new(MAIN),
        subagent: Some(SubagentScope::new(SUBAGENT)),
    });

    let mut fork = DiscoveredSession::new(NativeSessionId::new(FORK));
    fork.cwd = Some("/home/user/my project".into());
    fork.title = Some("Test and Review Change (fork)".to_owned());
    fork.created_at = Some(Timestamp(1_797_789_600_000));
    fork.updated_at = Some(Timestamp(1_797_790_802_000));
    fork.fork = Some(ForkOrigin {
        session_id: NativeSessionId::new(MAIN),
        at: Some(Anchor::agy_step_index("9")),
    });

    let mut flagged = DiscoveredSession::new(NativeSessionId::new(FLAGGED));
    flagged.cwd = project;
    flagged.flagged = Some(FlagReason::MissingTranscript);

    assert_eq!(
        Home::pinned().reader().discover().unwrap(),
        [main, subagent, fork, flagged]
    );
}

#[test]
fn an_undecodable_transcript_is_flagged_and_hides_no_other() {
    let home = Home::pinned();
    fs::write(home.transcript(SUBAGENT), "not JSON\n").unwrap();
    assert!(matches!(
        find(&home, SUBAGENT).flagged,
        Some(FlagReason::Undecodable { .. })
    ));
    assert_eq!(find(&home, MAIN).flagged, None);
}

#[test]
fn conversations_missing_from_the_index_are_still_listed() {
    let home = Home::pinned();
    fs::remove_file(home.database("conversation_summaries")).unwrap();
    let sessions = home.reader().discover().unwrap();
    let ids: Vec<&str> = sessions.iter().map(|it| it.session_id.as_str()).collect();
    assert_eq!(ids, [MAIN, SUBAGENT, FORK, FLAGGED]);
}

#[test]
fn a_home_without_conversations_has_no_sessions() {
    assert_eq!(Home::empty().reader().discover().unwrap(), []);
}

#[test]
fn a_file_that_just_changed_means_the_conversation_is_being_written() {
    let home = Home::pinned();
    let database = home.database(&format!("conversations/{MAIN}"));
    for changed in [&home.transcript(MAIN), &database] {
        assert!(!find(&home, MAIN).being_written);
        touch(changed, Duration::from_secs(5));
        assert!(find(&home, MAIN).being_written, "{}", changed.display());
        assert!(!find(&home, SUBAGENT).being_written);
        touch(changed, Duration::from_secs(60 * 60));
    }
}

/// A tool can run for minutes without a write. But agy's index keeps saying that a conversation
/// runs after agy was killed, and Migration must not skip it forever.
#[test]
fn a_running_conversation_counts_as_being_written_for_longer() {
    let home = Home::pinned();
    let set_status = |status: &str| {
        let index = home.database("conversation_summaries");
        let sql = "UPDATE conversation_summaries SET status = ?1 WHERE conversation_id = ?2";
        let index = Connection::open(index).unwrap();
        index.execute(sql, [status, MAIN]).unwrap();
    };
    let age = |minutes: u64| {
        for path in [
            home.transcript(MAIN),
            home.database(&format!("conversations/{MAIN}")),
        ] {
            touch(&path, Duration::from_secs(minutes * 60));
        }
    };
    age(20);
    assert!(!find(&home, MAIN).being_written);
    set_status("CASCADE_RUN_STATUS_RUNNING");
    assert!(find(&home, MAIN).being_written);
    age(24 * 60);
    assert!(!find(&home, MAIN).being_written);
}

#[test]
fn other_references_in_a_conversation_are_not_forks() {
    let home = Home::pinned();
    let path = home.database(&format!("conversations/{FORK}"));
    // The same reference with the type for a compaction, and then one that is cut off.
    let database = Connection::open(path).unwrap();
    let mut reference: Vec<u8> = database
        .query_row("SELECT data FROM parent_references", [], |row| row.get(0))
        .unwrap();
    let kind = reference
        .windows(2)
        .position(|tag| tag == [0x28, 2])
        .unwrap();
    reference[kind + 1] = 1;
    for data in [&reference[..], &reference[..20]] {
        database
            .execute("UPDATE parent_references SET data = ?1", [data])
            .unwrap();
        assert_eq!(find(&home, FORK).fork, None);
    }
}

#[test]
fn a_path_with_uri_characters_works_as_a_home() {
    let home = Home::pinned();
    let odd = home.path().join("a?b#c%20d é");
    fs::create_dir(&odd).unwrap();
    for name in ["brain", "conversations", "conversation_summaries.db"] {
        fs::rename(home.path().join(name), odd.join(name)).unwrap();
    }
    let sessions = stead_harness::AgyReader::new(Path::new(&odd))
        .discover()
        .unwrap();
    assert_eq!(sessions[0].title.as_deref(), Some("Test and Review Change"));
    assert!(sessions[2].fork.is_some());
}
