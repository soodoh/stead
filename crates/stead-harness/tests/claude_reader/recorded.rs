//! The session files a real Claude Code left, in `fixtures/claude-sessions/<version>/home/`,
//! with the events the reader gives for them in `session.events.jsonl` beside it.
//! `cargo xtask record-harness claude session` records both. After a deliberate change to the
//! events, rewrite them with `UPDATE_HARNESS_EVENTS=<version>` and review the diff.

use std::fs;
use std::path::{Path, PathBuf};

use stead_harness::claude::ClaudeReader;
use stead_harness::event::{EventKind, NativeSessionId};
use stead_harness::reader::{DiscoveredSession, GrowthCheck, SessionEvent, SessionReader};

/// Every recorded version's directory.
fn versions() -> Vec<PathBuf> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/claude-sessions");
    let versions: Vec<PathBuf> = fs::read_dir(fixtures)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert!(!versions.is_empty(), "no recorded Claude session");
    versions
}

/// The recorded session itself, apart from its Subagent's.
fn recorded(reader: &ClaudeReader) -> (DiscoveredSession, Vec<DiscoveredSession>) {
    let sessions = reader.discover().unwrap();
    let (mut roots, subagents): (Vec<_>, Vec<_>) = sessions
        .into_iter()
        .partition(|session| session.parent.is_none());
    assert_eq!(roots.len(), 1);
    (roots.remove(0), subagents)
}

fn read(reader: &ClaudeReader, session: &NativeSessionId) -> Vec<SessionEvent> {
    reader.read(session, None).unwrap()
}

#[test]
fn the_recorded_session_reads_as_its_pinned_events() {
    let update = std::env::var("UPDATE_HARNESS_EVENTS").ok();
    for version in versions() {
        let reader = ClaudeReader::new(version.join("home"));
        let (root, _) = recorded(&reader);
        let lines: String = read(&reader, &root.session_id)
            .iter()
            .map(|event| serde_json::to_string(event).unwrap() + "\n")
            .collect();
        let pinned = version.join("session.events.jsonl");
        let name = version.file_name().unwrap().to_str().unwrap();
        if update.as_deref() == Some(name) {
            fs::write(&pinned, &lines).unwrap();
        }
        assert_eq!(lines, fs::read_to_string(pinned).unwrap(), "{name}");
    }
}

#[test]
fn the_recorded_session_reads_from_any_anchor_and_knows_when_it_grew() {
    for version in versions() {
        let reader = ClaudeReader::new(version.join("home"));
        let (root, _) = recorded(&reader);
        let all = read(&reader, &root.session_id);
        for (index, event) in all.iter().enumerate() {
            let anchor = event.event.anchor.as_ref().unwrap();
            let rest = reader.read(&root.session_id, Some(anchor)).unwrap();
            // What follows the anchor is an end of the whole, without the anchor's own events.
            assert!(all.ends_with(&rest), "{anchor:?}");
            assert!(rest.len() < all.len() - index, "{anchor:?}");
            assert_eq!(
                reader.has_grown(&root.session_id, anchor).unwrap(),
                !rest.is_empty(),
                "{anchor:?}"
            );
        }
    }
}

#[test]
fn the_recorded_session_is_discovered_with_its_subagent() {
    for version in versions() {
        let reader = ClaudeReader::new(version.join("home"));
        let (root, subagents) = recorded(&reader);
        assert_eq!(root.cwd, Some(PathBuf::from("/work")));
        assert_eq!(root.title.as_deref(), Some("Sum of the notes"));
        assert!(root.created_at.is_some() && root.updated_at >= root.created_at);
        assert_eq!(root.flagged, None);
        let [subagent] = &subagents[..] else {
            panic!("{} Subagents", subagents.len());
        };
        let parent = subagent.parent.as_ref().unwrap();
        assert_eq!(parent.session_id, root.session_id);
        // The link names the scope the Subagent has in the parent's events.
        let started = read(&reader, &root.session_id)
            .into_iter()
            .find_map(|event| match event.event.kind {
                EventKind::SubagentStarted { subagent, .. } => Some(subagent),
                _ => None,
            });
        assert_eq!(started, parent.subagent);
        let own = read(&reader, &subagent.session_id);
        assert!(!own.is_empty());
        assert!(own.iter().all(|event| event.event.scope == parent.subagent));
    }
}
