use std::time::Duration;

use serde_json::json;
use stead_harness::Timestamp;
use stead_harness::pi::PiReader;
use stead_harness::reader::{
    DiscoveredSession, FlagReason, ForkOrigin, ReaderError, SessionReader,
};

use crate::home::{DIR, Home, anchor, answer, call, id, said, set_age, tool_result, user};

fn discover(reader: &PiReader) -> Vec<DiscoveredSession> {
    reader.discover().unwrap()
}

fn ids(sessions: &[DiscoveredSession]) -> Vec<&str> {
    sessions
        .iter()
        .map(|session| session.session_id.as_str())
        .collect()
}

fn header(session: &str) -> serde_json::Value {
    json!({
        "type": "session",
        "version": 3,
        "id": session,
        "timestamp": "2026-12-20T18:00:00.000Z",
        "cwd": "/work",
    })
}

#[test]
fn every_session_is_listed_with_its_cwd_and_name() {
    let home = Home::pinned();
    let sessions = discover(&home.reader());
    assert_eq!(ids(&sessions), ["pi-branched", "pi-fork", "pi-tools"]);
    for session in &sessions {
        assert_eq!(session.cwd.as_deref(), Some("/work".as_ref()));
        assert!(!session.being_written);
        assert_eq!(session.flagged, None);
        assert_eq!(session.parent, None);
    }
    let titles: Vec<Option<&str>> = sessions.iter().map(|s| s.title.as_deref()).collect();
    assert_eq!(titles, [None, Some("Try the tools"), Some("Try the tools")]);
    assert_eq!(sessions[0].fork, None);
    assert_eq!(sessions[2].fork, None);
}

#[test]
fn a_fork_names_its_parent_and_the_last_entry_it_copied() {
    let home = Home::pinned();
    let fork = discover(&home.reader()).remove(1).fork.unwrap();
    assert_eq!(fork.session_id, id("pi-tools"));
    let at = fork.at.unwrap();
    // The fork holds the parent's whole conversation, so reading from there leaves it out.
    let new = home.reader().read(&id("pi-fork"), Some(&at)).unwrap();
    assert_eq!(said(&new), ["After the fork", "Answer to After the fork."]);
    let parent = home.reader().read(&id("pi-tools"), Some(&at)).unwrap();
    assert_eq!(said(&parent), [""; 0]);
}

#[test]
fn a_fork_whose_parent_is_gone_still_names_it() {
    let home = Home::pinned();
    std::fs::remove_file(home.file("pi-tools")).unwrap();
    let fork = discover(&home.reader()).remove(1).fork;
    let session_id = id("pi-tools");
    assert_eq!(
        fork,
        Some(ForkOrigin {
            session_id,
            at: None
        })
    );
}

#[test]
fn a_session_is_dated_from_its_header_to_its_last_entry() {
    let home = Home::empty();
    home.write("s", &[user("u1", None, "One")]);
    let session = discover(&home.reader()).remove(0);
    // 2026-12-20T18:00:00Z and 18:05:08Z, from GNU `date`.
    assert_eq!(
        session.created_at,
        Some(Timestamp::from_unix_millis(1_797_789_600_000))
    );
    assert_eq!(
        session.updated_at,
        Some(Timestamp::from_unix_millis(1_797_789_908_000))
    );
}

#[test]
fn the_latest_name_is_the_title_and_an_empty_one_clears_it() {
    let home = Home::empty();
    let name = |entry: &str, parent: &str, name: &str| {
        json!({
            "type": "session_info", "id": entry, "parentId": parent, "name": name,
        })
    };
    let path = home.write(
        "s",
        &[
            user("u1", None, "One"),
            name("n1", "u1", "Old"),
            name("n2", "n1", " New "),
        ],
    );
    assert_eq!(discover(&home.reader())[0].title.as_deref(), Some("New"));
    Home::append(&path, &format!("{}\n", name("n3", "n2", "")));
    assert_eq!(discover(&home.reader())[0].title, None);
}

#[test]
fn a_session_written_just_now_is_being_written() {
    let home = Home::empty();
    let path = home.write("s", &[user("u1", None, "One"), answer("a1", "u1", "First")]);
    let being_written = |age: u64| {
        set_age(&path, Duration::from_secs(age));
        discover(&home.reader())[0].being_written
    };
    assert!(being_written(5));
    assert!(!being_written(5 * 60));
}

#[test]
fn a_session_pi_has_to_answer_is_being_written_for_longer() {
    let home = Home::empty();
    let path = home.write("s", &[user("u1", None, "One"), call("a1", "u1", "c1")]);
    let being_written = |age: u64| {
        set_age(&path, Duration::from_secs(age));
        discover(&home.reader())[0].being_written
    };
    assert!(being_written(5 * 60));
    assert!(!being_written(2 * 60 * 60));
}

#[test]
fn what_cannot_be_decoded_is_listed_as_flagged_and_other_files_are_not_listed() {
    let home = Home::empty();
    home.write("good", &[]);
    home.write_lines(
        &format!("{DIR}/2026-01-01T00-00-00-000Z_old.jsonl"),
        &[json!({"type": "session", "id": "old"})],
    );
    home.write_lines(
        &format!("{DIR}/2026-01-01T00-00-00-000Z_broken.jsonl"),
        &[json!(1)],
    );
    home.write_lines(&format!("{DIR}/notes.jsonl"), &[json!({"note": "mine"})]);
    home.write_lines(&format!("{DIR}/2026-01-01T00-00-00-000Z_empty.jsonl"), &[]);
    let sessions = discover(&home.reader());
    assert_eq!(ids(&sessions), ["broken", "good", "old"]);
    let flagged: Vec<bool> = sessions
        .iter()
        .map(|s| matches!(s.flagged, Some(FlagReason::Undecodable { .. })))
        .collect();
    assert_eq!(flagged, [true, false, true]);
}

#[test]
fn a_home_without_sessions_lists_none() {
    assert_eq!(discover(&Home::empty().reader()), []);
}

#[test]
fn sessions_are_also_found_where_the_settings_put_them() {
    let home = Home::empty();
    home.write("default", &[]);
    std::fs::write(
        home.path().join("settings.json"),
        json!({"sessionDir": "~/elsewhere"}).to_string(),
    )
    .unwrap();
    // pi writes into a `sessionDir` without a directory for each `cwd`.
    home.write_lines(
        "user/elsewhere/2026-01-01T00-00-00-000Z_moved.jsonl",
        &[header("moved"), user("u1", None, "One")],
    );
    let reader = home.reader().with_user_home(home.path().join("user"));
    assert_eq!(ids(&discover(&reader)), ["default", "moved"]);
    assert_eq!(said(&reader.read(&id("moved"), None).unwrap()), ["One"]);
}

#[test]
fn the_session_directory_from_pis_environment_comes_before_the_settings() {
    let home = Home::empty();
    std::fs::write(
        home.path().join("settings.json"),
        json!({"sessionDir": home.path().join("settings-dir")}).to_string(),
    )
    .unwrap();
    for (dir, session) in [("settings-dir", "unused"), ("env-dir", "used")] {
        home.write_lines(
            &format!("{dir}/2026-01-01T00-00-00-000Z_{session}.jsonl"),
            &[header(session)],
        );
    }
    let reader = home.reader().with_session_dir(home.path().join("env-dir"));
    assert_eq!(ids(&discover(&reader)), ["used"]);
}

#[test]
fn a_session_in_two_places_is_listed_once_from_the_file_written_last() {
    let home = Home::empty();
    let stale = home.write("s", &[user("u1", None, "One")]);
    let fresh = home.write_lines(
        "sessions/--copy--/2026-01-01T00-00-00-000Z_s.jsonl",
        &[
            header("s"),
            user("u1", None, "One"),
            answer("a1", "u1", "First"),
        ],
    );
    set_age(&stale, Duration::from_secs(3 * 60 * 60));
    set_age(&fresh, Duration::from_secs(2 * 60 * 60));
    assert_eq!(ids(&discover(&home.reader())), ["s"]);
    let grown = home.reader().read(&id("s"), Some(&anchor("u1"))).unwrap();
    assert_eq!(said(&grown), ["First"]);
}

#[test]
fn a_fork_point_is_a_message_that_a_thread_item_is_anchored_at() {
    let home = Home::empty();
    let shared = [
        user("u1", None, "List"),
        call("a1", "u1", "c1"),
        tool_result("t1", "a1", "c1", "a.txt"),
    ];
    let parent = home.write("parent", &shared);
    let mut fork = header("fork");
    fork["parentSession"] = json!(parent);
    let mut lines = vec![fork];
    lines.extend(shared);
    home.write_lines(
        &format!("{DIR}/2026-01-01T00-00-00-000Z_fork.jsonl"),
        &lines,
    );
    let found = discover(&home.reader()).remove(0).fork.unwrap();
    assert_eq!(found.at, Some(anchor("a1")));
}

#[test]
#[cfg(unix)]
fn a_directory_that_cannot_be_read_does_not_hide_the_other_sessions() {
    use std::os::unix::fs::PermissionsExt as _;

    let home = Home::empty();
    home.write("s", &[user("u1", None, "One")]);
    let locked = home.path().join("sessions/--locked--");
    std::fs::create_dir_all(&locked).unwrap();
    let set_mode = |mode| {
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(0o000);
    let listed = home.reader().discover();
    let read = home.reader().read(&id("s"), None);
    set_mode(0o700);
    assert_eq!(ids(&listed.unwrap()), ["s"]);
    assert!(!read.unwrap().is_empty());
}

#[test]
fn a_session_in_a_format_that_cannot_be_read_keeps_what_its_header_says() {
    let home = Home::empty();
    let mut old = header("old");
    old.as_object_mut().unwrap().remove("version");
    // pi didn't name this file, so only its header says which session it holds.
    home.write_lines(&format!("{DIR}/mine.jsonl"), &[old]);
    let session = discover(&home.reader()).remove(0);
    assert_eq!(session.session_id, id("old"));
    assert_eq!(session.cwd.as_deref(), Some("/work".as_ref()));
    assert_eq!(
        session.created_at,
        Some(Timestamp::from_unix_millis(1_797_789_600_000))
    );
    assert!(matches!(
        session.flagged,
        Some(FlagReason::Undecodable { .. })
    ));
    let read = home.reader().read(&id("old"), None);
    assert!(matches!(read, Err(ReaderError::Flagged(_))), "{read:?}");
}
