//! Reading leaves no trace in agy's home, whatever state its databases are in.

use std::fs;
use std::path::Path;

use rusqlite::Connection;
use stead_harness::reader::{GrowthCheck, SessionReader};
use stead_harness::{Anchor, NativeSessionId};

use crate::home::Home;
use crate::read::{FLAGGED, FORK, MAIN, SUBAGENT};

/// Runs every kind of read, checks that no file changed or appeared, and returns the title of
/// the main conversation.
fn title_from_untouched_home(home: &Home) -> Option<String> {
    let before = home.snapshot();
    let reader = home.reader();
    let sessions = reader.discover().unwrap();
    for conversation in [MAIN, SUBAGENT, FORK, FLAGGED] {
        let session = NativeSessionId::new(conversation);
        let _ = reader.read(&session, None);
        let _ = reader.has_grown(&session, &Anchor::agy_step_index("0"));
    }
    let after = home.snapshot();
    let names = |snapshot: &[(std::path::PathBuf, _, _)]| -> Vec<_> {
        snapshot.iter().map(|(path, ..)| path.clone()).collect()
    };
    assert_eq!(names(&before), names(&after));
    assert!(before == after, "a file changed");
    sessions.into_iter().next().unwrap().title
}

/// Renames the main conversation without a checkpoint, and leaves the index as it is on disk
/// while agy runs: the new title is only in the write-ahead log.
fn rename_in_log(home: &Home, title: &str) {
    let index = home.database("conversation_summaries");
    let agy = Connection::open(&index).unwrap();
    agy.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    let sql = "UPDATE conversation_summaries SET title = ?1 WHERE conversation_id = ?2";
    agy.execute(sql, [title, MAIN]).unwrap();

    let copies = ["db", "db-wal", "db-shm"].map(|extension| index.with_extension(extension));
    let contents = copies.clone().map(|path| fs::read(path).unwrap());
    // Closing the connection writes the log back and deletes it.
    drop(agy);
    for (path, contents) in copies.iter().zip(contents) {
        fs::write(path, contents).unwrap();
    }
}

#[test]
fn a_closed_database_is_read_without_creating_a_log() {
    let home = Home::pinned();
    assert!(!home.path().join("conversation_summaries.db-wal").exists());
    assert_eq!(
        title_from_untouched_home(&home).as_deref(),
        Some("Test and Review Change")
    );
}

#[test]
fn a_database_that_agy_left_open_is_read_with_its_log() {
    let home = Home::pinned();
    rename_in_log(&home, "Renamed");
    assert_eq!(title_from_untouched_home(&home).as_deref(), Some("Renamed"));
}

#[test]
fn a_log_without_its_index_file_is_still_read() {
    let home = Home::pinned();
    rename_in_log(&home, "Renamed");
    fs::remove_file(home.path().join("conversation_summaries.db-shm")).unwrap();
    assert_eq!(title_from_untouched_home(&home).as_deref(), Some("Renamed"));
}

/// What agy leaves behind when it couldn't clean up.
#[test]
fn an_empty_log_is_left_alone() {
    let home = Home::pinned();
    rename_in_log(&home, "Renamed");
    let beside = |suffix: &str| {
        home.path()
            .join(format!("conversation_summaries.db{suffix}"))
    };
    let empty = |path: &Path| fs::write(path, "").unwrap();
    empty(&beside("-wal"));
    assert_eq!(
        title_from_untouched_home(&home).as_deref(),
        Some("Test and Review Change")
    );
    fs::remove_file(beside("-shm")).unwrap();
    assert_eq!(
        title_from_untouched_home(&home).as_deref(),
        Some("Test and Review Change")
    );
}

/// The writer is in this process, where SQLite shares its state between connections, so this
/// checks only that neither side stops the other.
#[test]
fn a_database_can_be_read_while_agy_writes_to_it() {
    let home = Home::pinned();
    let agy = Connection::open(home.database("conversation_summaries")).unwrap();
    for title in ["First", "Second"] {
        let sql = "UPDATE conversation_summaries SET title = ?1 WHERE conversation_id = ?2";
        agy.execute(sql, [title, MAIN]).unwrap();
        let sessions = home.reader().discover().unwrap();
        assert_eq!(sessions[0].title.as_deref(), Some(title));
    }
}
