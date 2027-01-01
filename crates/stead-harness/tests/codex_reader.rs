//! The Codex session reader over the session recorded in `fixtures/codex/<version>/session/`,
//! which `cargo xtask record-harness codex session` records, and over Codex homes written here
//! for what one recording doesn't hold.
//!
//! The recorded session runs a command and a Subagent, is named, and is then forked.
//! `session.events.jsonl` beside it pins the Harness events of its first session. After a
//! deliberate change to them, rewrite it with `UPDATE_HARNESS_EVENTS=<version>/session` and
//! review the diff.

mod codex_home;
mod session_checks;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use ruzstd::encoding::{CompressionLevel, compress_to_vec};
use serde_json::{Value, json};
use stead_harness::codex::CodexReader;
use stead_harness::command::{Attachment, ContentBlock};
use stead_harness::event::{
    Anchor, AnchorKind, EventKind, NativeSessionId, SubagentOutcome, SubagentScope, ToolCallStatus,
    ToolKind, TurnOutcome,
};
use stead_harness::reader::{
    FlagReason, ForkOrigin, ParentLink, ReaderError, SessionEvent, SessionReader,
};
use stead_harness::time::Timestamp;

use crate::codex_home::{VERSION, fixtures, recorded};
use crate::session_checks::check_home;

/// The recorded session, the Subagent it started, and the fork made of it.
const ROOT: &str = "00000000-0000-4000-8000-000000000001";
const CHILD: &str = "00000000-0000-4000-8000-000000000012";
const FORK: &str = "00000000-0000-4000-8000-000000000002";

fn id(session: &str) -> NativeSessionId {
    NativeSessionId::new(session)
}

fn read(reader: &CodexReader, session: &str) -> Vec<SessionEvent> {
    reader.read(&id(session), None).unwrap()
}

/// Each event in one line: whose it is, what it is and what it says.
fn outline(events: &[SessionEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| {
            let scope = match &event.event.scope {
                Some(scope) if scope.as_str() == CHILD => "child ",
                Some(_) => "other ",
                None => "",
            };
            let start = |text: &str| text.chars().take(24).collect::<String>();
            let what = match &event.event.kind {
                EventKind::TurnStarted { .. } => "turn".to_owned(),
                EventKind::TurnFinished { outcome } => format!("turn {outcome:?}"),
                EventKind::UserMessage { content, .. } => match content.as_slice() {
                    [ContentBlock::Text { text }] => format!("user {}", start(text)),
                    other => format!("user {other:?}"),
                },
                EventKind::AssistantTextDelta { delta, .. } => {
                    format!("assistant {}", start(delta))
                }
                EventKind::ReasoningDelta { delta, .. } => format!("reasoning {}", start(delta)),
                EventKind::ToolCallStarted {
                    tool_name, title, ..
                } => format!("call {tool_name}: {}", start(title)),
                EventKind::ToolCallFinished { status, .. } => format!("result {status:?}"),
                EventKind::SubagentStarted { description, .. } => {
                    format!("subagent {description}")
                }
                EventKind::SubagentFinished { outcome, .. } => {
                    format!("subagent {outcome:?}")
                }
                _ => return None,
            };
            Some(format!("{scope}{what}"))
        })
        .collect()
}

#[test]
fn a_full_read_returns_the_conversation_and_tells_its_subagent() {
    assert_eq!(
        outline(&read(&recorded(), ROOT)),
        [
            "turn",
            "user First run the command `c",
            "assistant I’ll read `notes.txt` fi",
            "call exec_command: cat notes.txt",
            "result Completed",
            "call spawn_agent: spawn_agent",
            "subagent Gibbs",
            "result Completed",
            "assistant The numbers are `12`, `7",
            "call wait_agent: wait_agent",
            "subagent Completed",
            "result Completed",
            "reasoning **Evaluating computation",
            "assistant The closest is 12 × 7 + ",
            "turn Completed",
        ]
    );
}

#[test]
fn events_carry_the_details_of_their_records() {
    let events = read(&recorded(), ROOT);
    let found = |wanted: fn(&EventKind) -> bool| {
        events
            .iter()
            .find(|event| wanted(&event.event.kind))
            .unwrap()
    };

    let user = found(|kind| matches!(kind, EventKind::UserMessage { .. }));
    assert_eq!(
        user.event.anchor,
        Some(Anchor::new(AnchorKind::CodexOrdinal, "8"))
    );
    // 2026-12-23T08:35:11.593Z or later, when the Turn's first message was recorded.
    assert!(user.timestamp >= Some(Timestamp::from_unix_millis(1_798_014_911_593)));

    let call = found(|kind| matches!(kind, EventKind::ToolCallStarted { .. }));
    let EventKind::ToolCallStarted {
        call_id,
        tool_kind,
        input,
        ..
    } = &call.event.kind
    else {
        unreachable!()
    };
    assert_eq!(call_id.as_str(), "call_3498ec9e561d46eba41c847464c0c180");
    assert_eq!(*tool_kind, ToolKind::Command);
    assert_eq!(*input, json!({"cmd": "cat notes.txt", "workdir": "/work"}));

    let result = found(|kind| matches!(kind, EventKind::ToolCallFinished { .. }));
    let EventKind::ToolCallFinished { result, .. } = &result.event.kind else {
        unreachable!()
    };
    let output = result.as_ref().unwrap().as_str().unwrap();
    assert!(output.ends_with("Output:\n12\n7\n30\n"), "{output}");

    let started = found(|kind| matches!(kind, EventKind::SubagentStarted { .. }));
    assert_eq!(started.event.scope, None);
    let EventKind::SubagentStarted {
        subagent,
        call_id,
        prompt,
        agent_type,
        ..
    } = &started.event.kind
    else {
        unreachable!()
    };
    assert_eq!(subagent, &SubagentScope::new(CHILD));
    assert_eq!(
        call_id.as_ref().unwrap().as_str(),
        "call_519a79dc34bf4109a9753c627b4ad40b"
    );
    assert!(prompt.as_ref().unwrap().starts_with("Using the numbers 12"));
    assert_eq!(*agent_type, None);

    let finished = found(|kind| matches!(kind, EventKind::SubagentFinished { .. }));
    assert_eq!(
        finished.event.kind,
        EventKind::SubagentFinished {
            subagent: SubagentScope::new(CHILD),
            outcome: SubagentOutcome::Completed,
            result: Some("`12 × 7 + 30 = 114`, which is 14 away from 100.".to_owned()),
        }
    );
}

#[test]
fn a_read_from_an_anchor_returns_only_what_follows() {
    let reader = recorded();
    let all = read(&reader, ROOT);

    // Every anchor, those of the Subagent's start and end included, splits the session where its record ends.
    for (at, event) in all.iter().enumerate() {
        let anchor = event.event.anchor.clone().unwrap();
        let last = all
            .iter()
            .rposition(|other| other.event.anchor.as_ref() == Some(&anchor))
            .unwrap();
        let rest = reader.read(&id(ROOT), Some(&anchor)).unwrap();
        assert_eq!(rest, all[last + 1..], "after event {at}");
    }
}

#[test]
fn an_unknown_session_or_anchor_is_an_error() {
    let reader = recorded();

    let session = reader.read(&id("00000000-0000-4000-8000-000000000999"), None);
    assert!(
        matches!(session, Err(ReaderError::SessionNotFound(_))),
        "{session:?}"
    );

    for anchor in [
        Anchor::new(AnchorKind::CodexOrdinal, "9999"),
        Anchor::claude_uuid("8"),
    ] {
        let read = reader.read(&id(ROOT), Some(&anchor));
        assert!(
            matches!(read, Err(ReaderError::AnchorNotFound(_))),
            "{read:?}"
        );
    }
}

#[test]
fn a_fork_reads_what_it_inherited_and_then_its_own_turns() {
    let reader = recorded();

    let fork = outline(&read(&reader, FORK));

    let inherited: Vec<String> = outline(&read(&reader, ROOT))
        .into_iter()
        .filter(|line| !line.starts_with("subagent "))
        .collect();
    let (before, own) = fork.split_at(inherited.len());
    assert_eq!(before, inherited);
    assert_eq!(
        own,
        [
            "turn",
            "user Reply with the single wo",
            "assistant ok",
            "turn Completed"
        ]
    );

    // Read from its fork point, it holds only what is its own.
    let sessions = reader.discover().unwrap();
    let forked = sessions
        .iter()
        .find(|session| session.session_id == id(FORK));
    let at = forked.unwrap().fork.as_ref().unwrap().at.clone().unwrap();
    assert_eq!(outline(&reader.read(&id(FORK), Some(&at)).unwrap()), own);
}

#[test]
fn a_subagents_own_session_holds_its_conversation_in_its_scope() {
    assert_eq!(
        outline(&read(&recorded(), CHILD)),
        [
            "child user Using the numbers 12, 7,",
            "child reasoning **Solving the puzzle**\n\n",
            "child assistant `12 × 7 + 30 = 114`, whi",
        ]
    );
}

#[test]
fn discovery_reports_every_session() {
    let mut sessions = recorded().discover().unwrap();
    sessions.sort_by_key(|session| session.created_at);

    let [root, child, fork] = sessions.as_slice() else {
        panic!("{sessions:#?}");
    };
    for session in [root, child, fork] {
        assert_eq!(session.cwd, Some(PathBuf::from("/work")));
        assert!(!session.being_written);
        assert_eq!(session.flagged, None);
        assert!(session.updated_at > session.created_at);
    }

    assert_eq!(root.session_id, id(ROOT));
    assert_eq!(root.title.as_deref(), Some("Get close to 100"));
    // 2026-12-23T08:35:11.528Z, when the session started.
    assert_eq!(
        root.created_at,
        Some(Timestamp::from_unix_millis(1_798_014_911_528))
    );
    assert_eq!(root.parent, None);
    assert_eq!(root.fork, None);

    assert_eq!(child.session_id, id(CHILD));
    assert_eq!(child.title, None);
    assert_eq!(
        child.parent,
        Some(ParentLink {
            session_id: id(ROOT),
            subagent: Some(SubagentScope::new(CHILD)),
        })
    );
    assert_eq!(child.fork, None);

    assert_eq!(fork.session_id, id(FORK));
    assert_eq!(fork.title.as_deref(), Some("Get close to 100"));
    assert_eq!(fork.parent, None);
    // The end of the first Turn, record 36, is the last that the fork kept.
    assert_eq!(
        fork.fork,
        Some(ForkOrigin {
            session_id: id(ROOT),
            at: Some(Anchor::new(AnchorKind::CodexOrdinal, "36")),
        })
    );
}

#[test]
fn a_home_without_sessions_has_none() {
    let home = tempfile::tempdir().unwrap();

    assert_eq!(CodexReader::new(home.path()).discover().unwrap(), []);
}

/// Session ids of the homes written here.
const ONE: &str = "01a00000-0000-7000-8000-000000000001";
const TWO: &str = "01a00000-0000-7000-8000-000000000002";
/// The id of a rollout that a revert started.
const REVERT: &str = "01a00000-0000-7000-8000-00000000000a";

fn rollout_path(home: &Path, time: &str, ids: &str) -> PathBuf {
    let day = home.join("sessions/2026/12/01");
    fs::create_dir_all(&day).unwrap();
    day.join(format!("rollout-2026-12-01T{time}-{ids}.jsonl"))
}

/// Writes a rollout of one record a second, without ordinals, as older versions of Codex did.
fn write_legacy(path: &Path, records: &[(&str, Value)]) {
    let text: String = records
        .iter()
        .enumerate()
        .map(|(second, (kind, payload))| {
            let timestamp = format!("2026-12-01T10:00:{second:02}.000Z");
            json!({"timestamp": timestamp, "type": kind, "payload": payload}).to_string() + "\n"
        })
        .collect();
    fs::write(path, text).unwrap();
}

fn meta(session: &str) -> (&'static str, Value) {
    (
        "session_meta",
        json!({"id": session, "cwd": "/repo", "timestamp": "2026-12-01T10:00:00.000Z"}),
    )
}

fn event(payload: Value) -> (&'static str, Value) {
    ("event_msg", payload)
}

fn response(payload: Value) -> (&'static str, Value) {
    ("response_item", payload)
}

fn turn_started() -> (&'static str, Value) {
    event(json!({"type": "task_started", "turn_id": "t"}))
}

fn turn_completed() -> (&'static str, Value) {
    event(json!({"type": "task_complete", "turn_id": "t"}))
}

fn said(message: &str) -> (&'static str, Value) {
    event(json!({"type": "user_message", "message": message}))
}

fn replied(message: &str) -> (&'static str, Value) {
    event(json!({"type": "agent_message", "message": message}))
}

/// One record of a recent Codex, which numbers them.
fn paginated(ordinal: u64, (kind, payload): (&str, Value)) -> String {
    let timestamp = "2026-12-01T10:00:00.000Z";
    json!({"timestamp": timestamp, "ordinal": ordinal, "type": kind, "payload": payload})
        .to_string()
        + "\n"
}

/// A user's message as a recent Codex records it.
fn message(text: &str) -> (&'static str, Value) {
    let item = json!({
        "type": "UserMessage", "id": text, "content": [{"type": "text", "text": text}],
    });
    event(json!({"type": "item_completed", "item": item}))
}

/// The first record of a session that continues `rollout` up to the ordinal `end`, and was
/// forked from `from` if it is a fork.
fn continuing(session: &str, rollout: &str, end: u64, from: Option<&str>) -> (&'static str, Value) {
    let base = json!({"thread_id": rollout, "end_ordinal_exclusive": end, "end_byte_offset": 0});
    (
        "session_meta",
        json!({"id": session, "history_base": base, "forked_from_id": from}),
    )
}

fn write_paginated(path: &Path, first: u64, records: &[(&'static str, Value)]) {
    let text: String = (first..)
        .zip(records)
        .map(|(ordinal, record)| paginated(ordinal, record.clone()))
        .collect();
    fs::write(path, text).unwrap();
}

/// The lines of [`outline`] for the user's messages, for rollouts written here without Turns.
fn asked(events: &[SessionEvent]) -> Vec<String> {
    let mut lines = outline(events);
    lines.retain(|line| line.starts_with("user "));
    lines
}

/// The anchor of the message `text` in `events`.
fn anchor_of(events: &[SessionEvent], text: &str) -> Anchor {
    events
        .iter()
        .find(|event| match &event.event.kind {
            EventKind::UserMessage { content, .. } => content == &[ContentBlock::text(text)],
            _ => false,
        })
        .and_then(|event| event.event.anchor.clone())
        .unwrap()
}

fn fork_point(reader: &CodexReader, session: &str) -> Option<Anchor> {
    let sessions = reader.discover().unwrap();
    let found = sessions.into_iter().find(|s| s.session_id == id(session));
    found.unwrap().fork.unwrap().at
}

fn listed(reader: &CodexReader) -> Vec<NativeSessionId> {
    let sessions = reader.discover().unwrap().into_iter();
    sessions.map(|session| session.session_id).collect()
}

fn file_bytes(home: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let mut dirs = vec![home.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let bytes = fs::read(&path).unwrap();
                files.push((path, bytes));
            }
        }
    }
    files.sort();
    files
}

/// Copies the recorded home, compressing every rollout as Codex does once it is cold.
fn compressed_recording() -> tempfile::TempDir {
    let recorded = fixtures().join(VERSION).join("session");
    let home = tempfile::tempdir().unwrap();
    for (path, bytes) in file_bytes(&recorded) {
        let target = home.path().join(path.strip_prefix(&recorded).unwrap());
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        if target.to_str().unwrap().contains("rollout-") {
            // Two frames, which a decoder must read one after the other.
            let (first, second) = bytes.split_at(bytes.len() / 2);
            let mut file = fs::File::create(target.with_extension("jsonl.zst")).unwrap();
            for part in [first, second] {
                file.write_all(&compress_to_vec(part, CompressionLevel::Fastest))
                    .unwrap();
            }
        } else {
            fs::write(target, bytes).unwrap();
        }
    }
    home
}

#[test]
fn compressed_rollouts_read_the_same_and_stay_as_they_are() {
    let home = compressed_recording();
    let before = file_bytes(home.path());
    let reader = CodexReader::new(home.path());

    for session in [ROOT, CHILD, FORK] {
        assert_eq!(read(&reader, session), read(&recorded(), session));
    }
    assert_eq!(reader.discover().unwrap(), recorded().discover().unwrap());
    assert_eq!(file_bytes(home.path()), before);
}

#[test]
fn an_older_rollout_reads_its_messages_and_tool_calls() {
    let home = tempfile::tempdir().unwrap();
    let call = |id: &str, name: &str, arguments: &str| {
        response(json!({
            "type": "function_call", "call_id": id, "name": name, "arguments": arguments,
        }))
    };
    let output = |id: &str, output: &str| {
        response(json!({"type": "function_call_output", "call_id": id, "output": output}))
    };
    write_legacy(
        &rollout_path(home.path(), "10-00-00", ONE),
        &[
            meta(ONE),
            turn_started(),
            response(json!({"type": "message", "role": "user", "content": []})),
            event(json!({
                "type": "user_message", "message": "Look",
                "images": ["data:image/png;base64,AA=="], "local_images": ["/repo/a.png"],
            })),
            event(json!({"type": "agent_reasoning", "text": "Thinking"})),
            call("c1", "shell", r#"{"command":["ls","-a"]}"#),
            output("c1", r#"{"output":"no","metadata":{"exit_code":2}}"#),
            response(json!({
                "type": "custom_tool_call", "call_id": "c2", "name": "apply_patch",
                "input": "*** Begin Patch",
            })),
            event(json!({"type": "patch_apply_end", "call_id": "c2", "success": false})),
            response(json!({
                "type": "custom_tool_call_output", "call_id": "c2", "output": "rejected",
            })),
            response(json!({
                "type": "function_call", "call_id": "c3", "name": "search",
                "namespace": "mcp__docs__", "arguments": "{}",
            })),
            response(json!({
                "type": "function_call_output", "call_id": "c3",
                "output": [{"type": "input_text", "text": "found"}],
            })),
            replied("Done"),
            event(json!({"type": "turn_aborted", "reason": "interrupted"})),
            turn_started(),
            said("Again"),
            event(json!({"type": "task_complete", "error": {"message": "Overloaded"}})),
        ],
    );

    let events = read(&CodexReader::new(home.path()), ONE);

    let tools: Vec<(String, ToolKind)> = events
        .iter()
        .filter_map(|event| match &event.event.kind {
            EventKind::ToolCallStarted {
                tool_name,
                tool_kind,
                title,
                ..
            } => Some((format!("{tool_name}: {title}"), *tool_kind)),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        [
            ("shell: ls -a".to_owned(), ToolKind::Command),
            ("apply_patch: apply_patch".to_owned(), ToolKind::Edit),
            (
                "mcp__docs__search: mcp__docs__search".to_owned(),
                ToolKind::Mcp
            ),
        ]
    );
    let results: Vec<(ToolCallStatus, Value)> = events
        .iter()
        .filter_map(|event| match &event.event.kind {
            EventKind::ToolCallFinished { status, result, .. } => {
                Some((*status, result.clone().unwrap()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [
            (
                ToolCallStatus::Failed,
                json!(r#"{"output":"no","metadata":{"exit_code":2}}"#)
            ),
            (ToolCallStatus::Failed, json!("rejected")),
            (ToolCallStatus::Completed, json!("found")),
        ]
    );
    let user = events.iter().find_map(|event| match &event.event.kind {
        EventKind::UserMessage { content, .. } => Some(content.clone()),
        _ => None,
    });
    assert_eq!(
        user.unwrap(),
        [
            ContentBlock::text("Look"),
            ContentBlock::attachment(Attachment::native(
                json!({"image_url": "data:image/png;base64,AA=="})
            )),
            ContentBlock::attachment(Attachment::path("/repo/a.png")),
        ]
    );
    let outcomes: Vec<&TurnOutcome> = events
        .iter()
        .filter_map(|event| match &event.event.kind {
            EventKind::TurnFinished { outcome } => Some(outcome),
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            &TurnOutcome::Interrupted,
            &TurnOutcome::Failed {
                error: "Overloaded".to_owned()
            },
        ]
    );
    // Records without an ordinal are anchored by their line.
    assert_eq!(
        events[0].event.anchor,
        Some(Anchor::new(AnchorKind::CodexOrdinal, "1"))
    );
    check_home(&CodexReader::new(home.path()));
}

#[test]
fn rolled_back_turns_are_left_out() {
    let home = tempfile::tempdir().unwrap();
    write_legacy(
        &rollout_path(home.path(), "10-00-00", ONE),
        &[
            meta(ONE),
            turn_started(),
            said("first"),
            turn_completed(),
            turn_started(),
            said("second"),
            turn_completed(),
            turn_started(),
            said("third"),
            turn_completed(),
            event(json!({"type": "thread_rolled_back", "num_turns": 2})),
            turn_started(),
            said("fourth"),
            turn_completed(),
        ],
    );

    assert_eq!(
        outline(&read(&CodexReader::new(home.path()), ONE)),
        [
            "turn",
            "user first",
            "turn Completed",
            "turn",
            "user fourth",
            "turn Completed",
        ]
    );
    check_home(&CodexReader::new(home.path()));
}

#[test]
fn a_reverted_session_reads_its_newest_rollout() {
    let home = tempfile::tempdir().unwrap();
    let original = rollout_path(home.path(), "10-00-00", ONE);
    write_paginated(
        &original,
        0,
        &[meta(ONE), message("kept"), message("reverted")],
    );
    let reverted = rollout_path(home.path(), "11-00-00", &format!("{ONE}_{REVERT}"));
    write_paginated(
        &reverted,
        2,
        &[continuing(ONE, ONE, 2, None), message("after")],
    );
    // A line that Codex is still writing.
    let mut file = fs::File::options().append(true).open(reverted).unwrap();
    file.write_all(br#"{"timestamp":"2026-12-01T1"#).unwrap();
    let reader = CodexReader::new(home.path());

    assert_eq!(asked(&read(&reader, ONE)), ["user kept", "user after"]);
    assert_eq!(reader.discover().unwrap().len(), 1);
    check_home(&reader);

    // Codex can archive the rollout that a session continues.
    fs::create_dir(home.path().join("archived_sessions")).unwrap();
    let archived = home
        .path()
        .join("archived_sessions")
        .join(original.file_name().unwrap());
    fs::rename(&original, &archived).unwrap();
    assert_eq!(asked(&read(&reader, ONE)), ["user kept", "user after"]);

    fs::remove_file(archived).unwrap();
    let read = reader.read(&id(ONE), None);
    assert!(
        matches!(
            read,
            Err(ReaderError::Flagged(FlagReason::Undecodable { .. }))
        ),
        "{read:?}"
    );
    assert!(reader.discover().unwrap()[0].flagged.is_some());
}

#[test]
fn an_anchor_that_a_revert_discarded_is_not_found_even_when_its_ordinal_is_reused() {
    let home = tempfile::tempdir().unwrap();
    write_paginated(
        &rollout_path(home.path(), "10-00-00", ONE),
        0,
        &[
            meta(ONE),
            message("kept"),
            message("dropped"),
            message("also dropped"),
        ],
    );
    let reader = CodexReader::new(home.path());
    let before = read(&reader, ONE);
    let (kept, discarded) = (
        anchor_of(&before, "kept"),
        anchor_of(&before, "also dropped"),
    );

    // The new rollout numbers its records from the cut, so "after" is record 3 again.
    write_paginated(
        &rollout_path(home.path(), "11-00-00", &format!("{ONE}_{REVERT}")),
        2,
        &[continuing(ONE, ONE, 2, None), message("after")],
    );

    let stale = reader.read(&id(ONE), Some(&discarded));
    assert!(
        matches!(stale, Err(ReaderError::AnchorNotFound(_))),
        "{stale:?}"
    );
    let rest = reader.read(&id(ONE), Some(&kept)).unwrap();
    assert_eq!(asked(&rest), ["user after"]);
    let after = anchor_of(&rest, "after");
    assert_eq!(reader.read(&id(ONE), Some(&after)).unwrap(), []);
    check_home(&reader);
}

#[test]
fn a_forks_point_stays_when_its_parent_is_reverted() {
    let home = tempfile::tempdir().unwrap();
    write_paginated(
        &rollout_path(home.path(), "10-00-00", ONE),
        0,
        &[
            meta(ONE),
            message("shared"),
            message("reverted"),
            message("inherited"),
        ],
    );
    write_paginated(
        &rollout_path(home.path(), "10-30-00", TWO),
        4,
        &[continuing(TWO, ONE, 4, Some(ONE)), message("own")],
    );
    write_paginated(
        &rollout_path(home.path(), "11-00-00", &format!("{ONE}_{REVERT}")),
        1,
        &[continuing(ONE, ONE, 1, None), message("new branch")],
    );
    let reader = CodexReader::new(home.path());

    let at = fork_point(&reader, TWO).unwrap();

    assert_eq!(at, anchor_of(&read(&reader, TWO), "inherited"));
    let own = reader.read(&id(TWO), Some(&at)).unwrap();
    assert_eq!(asked(&own), ["user own"]);
    check_home(&reader);
}

#[test]
fn a_reverted_fork_that_records_no_cutoff_keeps_its_fork_point() {
    let home = tempfile::tempdir().unwrap();
    write_paginated(
        &rollout_path(home.path(), "10-00-00", ONE),
        0,
        &[
            meta(ONE),
            message("inherited"),
            message("the parent's next"),
            message("the parent's last"),
        ],
    );
    write_paginated(
        &rollout_path(home.path(), "10-30-00", TWO),
        2,
        &[
            continuing(TWO, ONE, 2, Some(ONE)),
            message("own kept"),
            message("own dropped"),
        ],
    );
    // Its base is in the fork's own conversation, not where the fork was made.
    write_paginated(
        &rollout_path(home.path(), "11-00-00", &format!("{TWO}_{REVERT}")),
        4,
        &[continuing(TWO, TWO, 4, Some(ONE)), message("own after")],
    );
    let reader = CodexReader::new(home.path());

    let at = fork_point(&reader, TWO).unwrap();

    assert_eq!(at, anchor_of(&read(&reader, TWO), "inherited"));
    let own = reader.read(&id(TWO), Some(&at)).unwrap();
    assert_eq!(asked(&own), ["user own kept", "user own after"]);
    check_home(&reader);
}

#[test]
fn an_attached_fork_reads_only_its_own_turns() {
    let home = tempfile::tempdir().unwrap();
    write_paginated(
        &rollout_path(home.path(), "10-00-00", ONE),
        0,
        &[meta(ONE), turn("p1"), message("inherited")],
    );
    let (kind, mut side) = continuing(TWO, ONE, 3, Some(ONE));
    side["attached_thread"] = json!(true);
    write_paginated(
        &rollout_path(home.path(), "10-30-00", TWO),
        3,
        &[
            (kind, side),
            // The parent's Turn, which the fork was made in the middle of.
            event(json!({"type": "turn_aborted", "turn_id": "p1"})),
            turn("s1"),
            message("aside"),
        ],
    );
    let reader = CodexReader::new(home.path());

    let own = read(&reader, TWO);

    assert_eq!(outline(&own), ["turn", "user aside"]);
    let at = fork_point(&reader, TWO).unwrap();
    assert_eq!(at, anchor_of(&read(&reader, ONE), "inherited"));
    assert_eq!(reader.read(&id(TWO), Some(&at)).unwrap(), own);
    check_home(&reader);

    // A fork of the side chat goes on with what the side chat shows.
    write_paginated(
        &rollout_path(home.path(), "10-40-00", HELPER),
        7,
        &[
            continuing(HELPER, TWO, 7, Some(TWO)),
            turn("f1"),
            message("own"),
        ],
    );
    assert_eq!(
        outline(&read(&reader, HELPER)),
        ["turn", "user aside", "turn Interrupted", "turn", "user own"]
    );
    let at = fork_point(&reader, HELPER).unwrap();
    assert_eq!(at, anchor_of(&own, "aside"));
    check_home(&reader);
}

#[test]
fn an_unreadable_session_is_flagged_without_hiding_the_others() {
    let home = tempfile::tempdir().unwrap();
    write_legacy(&rollout_path(home.path(), "10-00-00", ONE), &[meta(ONE)]);
    let broken = rollout_path(home.path(), "11-00-00", TWO).with_extension("jsonl.zst");
    fs::write(broken, b"not zstd").unwrap();
    let reader = CodexReader::new(home.path());

    let sessions = reader.discover().unwrap();

    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].flagged, None);
    assert_eq!(sessions[1].session_id, id(TWO));
    assert!(
        matches!(sessions[1].flagged, Some(FlagReason::Undecodable { .. })),
        "{sessions:?}"
    );
    let read = reader.read(&id(TWO), None);
    assert!(matches!(read, Err(ReaderError::Flagged(_))), "{read:?}");
}

#[cfg(unix)]
#[test]
fn a_session_that_a_writer_has_locked_is_being_written() {
    let home = tempfile::tempdir().unwrap();
    write_legacy(&rollout_path(home.path(), "10-00-00", ONE), &[meta(ONE)]);
    let locks = home.path().join("thread-writer-locks");
    fs::create_dir(&locks).unwrap();
    let lock = fs::File::create(locks.join(format!("{ONE}.lock"))).unwrap();
    let reader = CodexReader::new(home.path());
    let being_written = || reader.discover().unwrap()[0].being_written;

    // Codex holds this lock while it writes the session.
    lock.lock().unwrap();
    assert!(being_written());

    // A lock file left behind by a Codex that crashed is not held. Only Linux can tell.
    lock.unlock().unwrap();
    assert_eq!(being_written(), !cfg!(target_os = "linux"));
}

/// The session `TWO` as a Subagent that `ONE` started.
fn subagent_meta() -> (&'static str, Value) {
    let (kind, mut meta) = meta(TWO);
    meta["parent_thread_id"] = json!(ONE);
    (kind, meta)
}

fn turn(id: &str) -> (&'static str, Value) {
    event(json!({"type": "task_started", "turn_id": id}))
}

fn spawned(call_id: &str) -> [(&'static str, Value); 2] {
    let output = json!({"agent_id": TWO}).to_string();
    [
        response(json!({
            "type": "function_call", "call_id": call_id, "name": "spawn_agent",
            "arguments": "{}",
        })),
        response(json!({"type": "function_call_output", "call_id": call_id, "output": output})),
    ]
}

#[test]
fn an_older_subagent_leaves_out_the_history_copied_from_its_parent() {
    let home = tempfile::tempdir().unwrap();
    let [call, output] = spawned("c1");
    write_legacy(
        &rollout_path(home.path(), "10-00-00", ONE),
        &[meta(ONE), turn("p1"), said("Ask a helper"), call, output],
    );
    write_legacy(
        &rollout_path(home.path(), "10-00-04", TWO),
        &[
            subagent_meta(),
            // What Codex copies of the parent, as context for the model.
            meta(ONE),
            turn("p1"),
            said("Ask a helper"),
            turn("s1"),
            said("Help"),
            replied("Helped"),
        ],
    );
    let reader = CodexReader::new(home.path());

    assert_eq!(
        outline(&read(&reader, TWO)),
        ["other user Help", "other assistant Helped"]
    );
    check_home(&reader);
    let parent = read(&reader, ONE);
    let started = parent.iter().find_map(|event| match &event.event.kind {
        EventKind::SubagentStarted {
            call_id, prompt, ..
        } => Some((call_id.clone(), prompt.clone())),
        _ => None,
    });
    let (call_id, prompt) = started.unwrap();
    assert_eq!(call_id.unwrap().as_str(), "c1");
    assert_eq!(prompt.as_deref(), Some("Help"));
    let asked = outline(&parent)
        .iter()
        .filter(|line| line.ends_with("user Ask a helper"))
        .count();
    assert_eq!(asked, 1);

    // Archiving the parent leaves the Subagent where it is.
    let archived = home.path().join("archived_sessions");
    fs::create_dir(&archived).unwrap();
    let original = rollout_path(home.path(), "10-00-00", ONE);
    fs::rename(&original, archived.join(original.file_name().unwrap())).unwrap();
    assert_eq!(
        outline(&read(&reader, TWO)),
        ["other user Help", "other assistant Helped"]
    );
}

#[test]
fn an_older_fork_of_a_subagent_reads_the_subagents_conversation() {
    let home = tempfile::tempdir().unwrap();
    write_legacy(
        &rollout_path(home.path(), "10-00-00", ONE),
        &[meta(ONE), turn("p1"), said("Ask a helper")],
    );
    let task = json!({
        "author": "/root", "recipient": "/root/helper", "content": "Help", "trigger_turn": true,
    });
    let mut records = vec![
        subagent_meta(),
        meta(ONE),
        turn("p1"),
        said("Ask a helper"),
        turn("s1"),
        ("inter_agent_communication", task),
        replied("Helped"),
        turn_completed(),
    ];
    write_legacy(&rollout_path(home.path(), "10-00-04", TWO), &records);
    // The fork copies all that the Subagent's rollout holds.
    let (kind, mut fork) = meta(HELPER);
    fork["forked_from_id"] = json!(TWO);
    records.insert(0, (kind, fork));
    records.extend([turn("f1"), said("own")]);
    write_legacy(&rollout_path(home.path(), "10-10-00", HELPER), &records);
    let reader = CodexReader::new(home.path());

    assert_eq!(
        outline(&read(&reader, HELPER)),
        [
            "turn",
            "user Help",
            "assistant Helped",
            "turn Completed",
            "turn",
            "user own",
        ]
    );
    check_home(&reader);
}

#[test]
fn a_rolled_back_turn_takes_the_subagent_it_started_with_it() {
    let home = tempfile::tempdir().unwrap();
    let [call, output] = spawned("c1");
    write_legacy(
        &rollout_path(home.path(), "10-00-00", ONE),
        &[
            meta(ONE),
            turn("p1"),
            said("Ask a helper"),
            call,
            output,
            event(json!({"type": "thread_rolled_back", "num_turns": 1})),
        ],
    );
    write_legacy(
        &rollout_path(home.path(), "10-00-04", TWO),
        &[subagent_meta(), turn("s1"), said("Help")],
    );
    let reader = CodexReader::new(home.path());

    assert_eq!(read(&reader, ONE), []);
    assert_eq!(listed(&reader), [id(ONE)]);
    check_home(&reader);
}

/// Session ids of Subagents.
const HELPER: &str = "01a00000-0000-7000-8000-000000000003";
const NESTED: &str = "01a00000-0000-7000-8000-000000000004";
const REVIEW: &str = "01a00000-0000-7000-8000-000000000005";

/// The seconds of the day at a time such as `10:30:00`.
fn seconds(clock: &str) -> i64 {
    let parts = clock.split(':').map(|part| part.parse::<i64>().unwrap());
    parts.fold(0, |total, part| total * 60 + part)
}

/// Writes a rollout of a recent Codex that starts at `clock` and gets one record a second.
fn write_clocked(home: &Path, clock: &str, ids: &str, first: u64, records: &[(&str, Value)]) {
    let text: String = (0..)
        .zip(records)
        .map(|(at, (kind, payload))| {
            let seconds = seconds(clock) + at;
            let (hour, minute) = (seconds / 3600, seconds / 60 % 60);
            let timestamp = format!("2026-12-01T{hour:02}:{minute:02}:{:02}.000Z", seconds % 60);
            let mut payload = payload.clone();
            if *kind == "session_meta" {
                payload["timestamp"] = json!(timestamp);
            }
            let ordinal = first + u64::try_from(at).unwrap();
            json!({"timestamp": timestamp, "ordinal": ordinal, "type": kind, "payload": payload})
                .to_string()
                + "\n"
        })
        .collect();
    fs::write(rollout_path(home, &clock.replace(':', "-"), ids), text).unwrap();
}

/// The first record of the session `child`, which `parent` started as a Subagent.
fn child_meta(child: &str, parent: &str) -> (&'static str, Value) {
    (
        "session_meta",
        json!({"id": child, "cwd": "/repo", "parent_thread_id": parent}),
    )
}

/// The record that a multi-agent v2 `spawn_agent` started the session `child`.
fn started(child: &str) -> (&'static str, Value) {
    let item = json!({
        "type": "SubAgentActivity", "id": format!("call-{child}"), "kind": "started",
        "agent_thread_id": child, "agent_path": "/root/helper",
    });
    event(json!({"type": "item_completed", "item": item}))
}

/// A message to an agent as multi-agent v2 delivers it.
fn mail(kind: &str, recipient: &str, payload: &str) -> (&'static str, Value) {
    let text = format!(
        "Message Type: {kind}\nTask name: {recipient}\nSender: /root/other\nPayload:\n{payload}"
    );
    response(json!({
        "type": "agent_message", "author": "/root/other", "recipient": recipient,
        "content": [{"type": "input_text", "text": text}],
    }))
}

fn answer(text: &str) -> (&'static str, Value) {
    let item = json!({
        "type": "AgentMessage", "id": text, "content": [{"type": "Text", "text": text}],
    });
    event(json!({"type": "item_completed", "item": item}))
}

/// What the Subagents in `events` were asked when they started.
fn prompts(events: &[SessionEvent]) -> Vec<Option<&str>> {
    let started = events.iter().filter_map(|event| match &event.event.kind {
        EventKind::SubagentStarted { prompt, .. } => Some(prompt.as_deref()),
        _ => None,
    });
    started.collect()
}

#[test]
fn a_revert_takes_only_the_subagents_of_discarded_turns_with_it() {
    let home = tempfile::tempdir().unwrap();
    let named = "01a00000-0000-7000-8000-000000000006";
    write_clocked(
        home.path(),
        "10:00:00",
        ONE,
        0,
        &[
            meta(ONE),
            turn("p1"),
            message("first"),
            turn_completed(),
            turn("p2"),
            message("second"),
            started(named),
            turn_completed(),
        ],
    );
    write_clocked(
        home.path(),
        "10:30:00",
        &format!("{ONE}_{REVERT}"),
        4,
        &[
            continuing(ONE, ONE, 4, None),
            turn("p3"),
            message("third"),
            turn_completed(),
        ],
    );
    // A named Subagent in the discarded tail is taken back even without a creation timestamp.
    write_paginated(
        &rollout_path(home.path(), "10-00-06", named),
        0,
        &[child_meta(named, ONE), turn("s"), message("Help")],
    );
    // No record of the parent names the reviewer that `/review` starts.
    let review = |clock: &str, id: &str| {
        let records = [child_meta(id, ONE), turn("r"), message("Review")];
        write_clocked(home.path(), clock, id, 0, &records);
    };
    review("10:00:02", TWO);
    review("10:00:05", HELPER);
    review("10:30:02", REVIEW);
    let reader = CodexReader::new(home.path());

    assert_eq!(listed(&reader), [id(ONE), id(TWO), id(REVIEW)]);
    let mut events = read(&reader, ONE);
    events.retain(|event| matches!(event.event.kind, EventKind::SubagentStarted { .. }));
    let told: Vec<Option<Timestamp>> = events.iter().map(|event| event.timestamp).collect();
    // From the start of 2026-12-01.
    let time = |clock| Some(Timestamp(1_796_083_200_000 + seconds(clock) * 1000));
    assert_eq!(told, [time("10:00:02"), time("10:30:02")]);
    // The revert's rollout is newer than the session.
    assert_eq!(reader.discover().unwrap()[0].created_at, time("10:00:00"));
    check_home(&reader);
}

#[test]
fn a_revert_to_before_the_first_turn_keeps_when_the_session_started() {
    let home = tempfile::tempdir().unwrap();
    let write = |clock: &str, ids: &str, first: u64, records: &[(&str, Value)]| {
        write_clocked(home.path(), clock, ids, first, records);
    };
    let again = |session: &str, rollout: &str| format!("{session}_{rollout}");
    let first = |text: &str| [turn("t"), message(text), turn_completed()];
    write(
        "10:00:00",
        ONE,
        0,
        &[&[meta(ONE)][..], &first("typo")].concat(),
    );
    let fork = || continuing(TWO, ONE, 4, Some(ONE));
    write(
        "10:10:00",
        TWO,
        4,
        &[&[fork()][..], &first("typo")].concat(),
    );
    // Neither continues the rollout that the session started with.
    write(
        "10:30:00",
        &again(ONE, REVERT),
        1,
        &[&[meta(ONE)][..], &first("fixed")].concat(),
    );
    let records = [fork(), turn("t"), message("own"), started(HELPER)];
    let other_revert = "01a00000-0000-7000-8000-00000000000b";
    write("10:40:00", &again(TWO, other_revert), 4, &records);
    // Nor does a Subagent.
    let helper = |text: &str| [child_meta(HELPER, TWO), turn("s"), message(text)];
    write("10:40:04", HELPER, 0, &helper("typo"));
    let last_revert = "01a00000-0000-7000-8000-00000000000c";
    write("10:50:00", &again(HELPER, last_revert), 1, &helper("Help"));
    let reader = CodexReader::new(home.path());

    let sessions = reader.discover().unwrap();
    let created: Vec<_> = sessions.iter().map(|session| session.created_at).collect();
    let time = |clock| Some(Timestamp(1_796_083_200_000 + seconds(clock) * 1000));
    assert_eq!(
        created,
        [time("10:00:00"), time("10:10:00"), time("10:40:04")]
    );
    assert_eq!(asked(&read(&reader, ONE)), ["user fixed"]);
    let fork = read(&reader, TWO);
    assert_eq!(asked(&fork), ["user typo", "user own"]);
    assert_eq!(fork_point(&reader, TWO), Some(Anchor::codex_ordinal("3")));
    let told = fork
        .iter()
        .find(|event| matches!(event.event.kind, EventKind::SubagentStarted { .. }))
        .unwrap();
    assert_eq!(told.timestamp, time("10:40:04"));
    assert_eq!(
        told.event.anchor,
        Some(Anchor::codex_ordinal(format!("{HELPER}/0")))
    );
    assert_eq!(prompts(&fork), [Some("Help")]);
    check_home(&reader);
}

#[test]
fn a_rollback_takes_a_review_in_a_discarded_turn_with_it() {
    let home = tempfile::tempdir().unwrap();
    write_clocked(
        home.path(),
        "10:00:00",
        ONE,
        0,
        &[
            meta(ONE),
            turn("p1"),
            message("first"),
            turn_completed(),
            turn("p2"),
            message("second"),
            turn_completed(),
            event(json!({"type": "thread_rolled_back", "num_turns": 1})),
        ],
    );
    for (clock, id) in [("10:00:02", TWO), ("10:00:05", REVIEW)] {
        let records = [child_meta(id, ONE), turn("r"), message("Review")];
        write_clocked(home.path(), clock, id, 0, &records);
    }
    let reader = CodexReader::new(home.path());

    assert_eq!(listed(&reader), [id(ONE), id(TWO)]);
    check_home(&reader);
}

#[test]
fn a_fork_holds_the_subagents_that_a_revert_took_from_its_original() {
    let home = tempfile::tempdir().unwrap();
    write_clocked(
        home.path(),
        "10:00:00",
        ONE,
        0,
        &[
            meta(ONE),
            turn("p1"),
            message("first"),
            turn_completed(),
            turn("p2"),
            message("second"),
            started(HELPER),
            answer("asked"),
            turn_completed(),
            turn("p3"),
        ],
    );
    // It goes on for longer than what the fork keeps of its parent.
    write_clocked(
        home.path(),
        "10:00:06",
        HELPER,
        0,
        &[
            child_meta(HELPER, ONE),
            turn("s1"),
            mail("NEW_TASK", "/root/helper", "Help"),
            started(NESTED),
            answer("Helped"),
            turn_completed(),
        ],
    );
    write_clocked(
        home.path(),
        "10:00:08",
        NESTED,
        0,
        &[child_meta(NESTED, HELPER), turn("n1"), message("Dig")],
    );
    // One that ONE's records don't name, and one from after the fork.
    write_clocked(
        home.path(),
        "10:00:07",
        REVIEW,
        0,
        &[child_meta(REVIEW, ONE), turn("r1"), message("Review")],
    );
    let later = "01a00000-0000-7000-8000-000000000006";
    write_clocked(
        home.path(),
        "10:00:10",
        later,
        0,
        &[child_meta(later, ONE), turn("r2"), message("Later")],
    );
    write_clocked(
        home.path(),
        "10:20:00",
        TWO,
        9,
        &[
            continuing(TWO, ONE, 9, Some(ONE)),
            turn("f1"),
            message("own"),
            turn_completed(),
        ],
    );
    let reader = CodexReader::new(home.path());

    // While the original lists them, the fork doesn't repeat them.
    assert_eq!(listed(&reader).len(), 6);
    assert_eq!(prompts(&read(&reader, TWO)), []);
    check_home(&reader);

    write_clocked(
        home.path(),
        "10:30:00",
        &format!("{ONE}_{REVERT}"),
        4,
        &[continuing(ONE, ONE, 4, None), turn("p4"), message("third")],
    );

    assert_eq!(listed(&reader), [id(ONE), id(TWO)]);
    assert_eq!(prompts(&read(&reader, ONE)), []);
    let fork = read(&reader, TWO);
    assert_eq!(prompts(&fork), [Some("Help"), Some("Review"), Some("Dig")]);
    let lines = outline(&fork);
    for line in [
        "other user Help",
        "other user Dig",
        "other assistant Helped",
        "other user Review",
        "subagent Completed",
    ] {
        assert_eq!(lines.iter().filter(|l| *l == line).count(), 1, "{lines:?}");
    }
    let own = ["turn", "user own", "turn Completed"];
    assert_eq!(
        lines[lines.len() - 4..],
        [&["turn Completed"], &own[..]].concat()
    );
    let at = fork_point(&reader, TWO).unwrap();
    let rest = reader.read(&id(TWO), Some(&at)).unwrap();
    assert_eq!(outline(&rest), own);
    check_home(&reader);
}

#[test]
fn the_task_of_a_multi_agent_v2_subagent_is_its_users_message() {
    let home = tempfile::tempdir().unwrap();
    write_clocked(
        home.path(),
        "10:00:00",
        ONE,
        0,
        &[
            meta(ONE),
            turn("p1"),
            message("Ask helpers"),
            started(TWO),
            started(HELPER),
            mail("FINAL_ANSWER", "/root", "Helped"),
            answer("Done"),
            turn_completed(),
        ],
    );
    write_clocked(
        home.path(),
        "10:00:03",
        TWO,
        0,
        &[
            child_meta(TWO, ONE),
            turn("s1"),
            mail("NEW_TASK", "/root/helper", "Help\nPayload:\nme"),
            mail("MESSAGE", "/root/helper", "By the way"),
            answer("Helped"),
            turn_completed(),
        ],
    );
    let encrypted = response(json!({
        "type": "agent_message", "author": "/root", "recipient": "/root/secret",
        "content": [
            {
                "type": "input_text",
                "text": "Message Type: NEW_TASK\nTask name: /root/secret\nSender: /root\nPayload:\n",
            },
            {"type": "encrypted_content", "encrypted_content": "gAAAA"},
        ],
    }));
    write_clocked(
        home.path(),
        "10:00:04",
        HELPER,
        0,
        &[
            child_meta(HELPER, ONE),
            turn("s2"),
            encrypted,
            answer("Hidden"),
        ],
    );
    let reader = CodexReader::new(home.path());

    assert_eq!(
        outline(&read(&reader, TWO)),
        ["other user Help\nPayload:\nme", "other assistant Helped"]
    );
    assert_eq!(outline(&read(&reader, HELPER)), ["other assistant Hidden"]);
    let parent = read(&reader, ONE);
    assert_eq!(prompts(&parent), [Some("Help\nPayload:\nme"), None]);
    assert_eq!(asked(&parent), ["user Ask helpers"]);
    check_home(&reader);
}

#[test]
fn a_fork_of_a_subagent_reads_the_subagents_conversation() {
    let home = tempfile::tempdir().unwrap();
    write_clocked(
        home.path(),
        "10:00:00",
        ONE,
        0,
        &[meta(ONE), turn("p1"), message("Ask"), started(TWO)],
    );
    let (kind, mut subagent) = child_meta(TWO, ONE);
    subagent["forked_from_id"] = json!(ONE);
    subagent["subagent_history_start_ordinal"] = json!(4);
    write_clocked(
        home.path(),
        "10:00:03",
        TWO,
        0,
        &[
            (kind, subagent),
            // What Codex copies of the parent, as context for the model.
            turn("p1"),
            response(json!({
                "type": "function_call", "call_id": "c1", "name": "shell", "arguments": "{}",
            })),
            turn_completed(),
            turn("s1"),
            mail("NEW_TASK", "/root/helper", "Help"),
            answer("Helped"),
            turn_completed(),
        ],
    );
    // Another Subagent of the first session, which its records don't name.
    write_clocked(
        home.path(),
        "10:00:04",
        REVIEW,
        0,
        &[child_meta(REVIEW, ONE), turn("r1"), message("Review")],
    );
    write_clocked(
        home.path(),
        "10:20:00",
        HELPER,
        8,
        &[
            continuing(HELPER, TWO, 8, Some(TWO)),
            turn("f1"),
            message("own"),
        ],
    );
    let reader = CodexReader::new(home.path());

    assert_eq!(
        outline(&read(&reader, TWO)),
        ["other user Help", "other assistant Helped"]
    );
    let fork = read(&reader, HELPER);
    let own = ["turn", "user own"];
    let inherited = ["turn", "user Help", "assistant Helped", "turn Completed"];
    assert_eq!(outline(&fork), [&inherited[..], &own[..]].concat());
    let at = fork_point(&reader, HELPER).unwrap();
    assert_eq!(at, Anchor::codex_ordinal("7"));
    let rest = reader.read(&id(HELPER), Some(&at)).unwrap();
    assert_eq!(outline(&rest), own);
    check_home(&reader);

    // The fork inherited nothing of the first session, whose Subagents aren't in it.
    let archived = home.path().join("archived_sessions");
    fs::create_dir(&archived).unwrap();
    for (clock, id) in [("10-00-03", TWO), ("10-00-04", REVIEW)] {
        let path = rollout_path(home.path(), clock, id);
        fs::rename(&path, archived.join(path.file_name().unwrap())).unwrap();
    }
    assert_eq!(read(&reader, HELPER), fork);
    check_home(&reader);
}

#[test]
fn an_older_multi_agent_v2_task_is_the_users_message_too() {
    let communication = |content: &str, trigger_turn: bool| {
        json!({
            "author": "/root", "recipient": "/root/helper", "other_recipients": [],
            "content": content, "trigger_turn": trigger_turn,
        })
    };
    let as_message = |communication: Value| {
        let text = communication.to_string();
        response(json!({
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}],
        }))
    };
    let home = tempfile::tempdir().unwrap();
    write_legacy(
        &rollout_path(home.path(), "10-00-00", TWO),
        &[
            subagent_meta(),
            turn("s1"),
            as_message(communication("Help", true)),
            as_message(communication("By the way", false)),
            ("inter_agent_communication", communication("More", true)),
            ("inter_agent_communication", communication("Or not", false)),
            replied("Helped"),
        ],
    );
    let reader = CodexReader::new(home.path());

    assert_eq!(
        outline(&read(&reader, TWO)),
        [
            "other user Help",
            "other user More",
            "other assistant Helped"
        ]
    );
    check_home(&reader);
}

#[test]
fn an_archived_subagents_conversation_is_read_with_its_parent() {
    let home = tempfile::tempdir().unwrap();
    let [call, output] = spawned("c1");
    write_legacy(
        &rollout_path(home.path(), "10-00-00", ONE),
        &[meta(ONE), turn("p1"), said("Ask a helper"), call, output],
    );
    let original = rollout_path(home.path(), "10-00-04", TWO);
    write_legacy(
        &original,
        &[subagent_meta(), turn("s1"), said("Help"), turn_completed()],
    );
    let archived = home.path().join("archived_sessions");
    fs::create_dir(&archived).unwrap();
    fs::rename(&original, archived.join(original.file_name().unwrap())).unwrap();
    let reader = CodexReader::new(home.path());

    let mut parent = outline(&read(&reader, ONE));
    // The calls and the Subagent are ordered by their times, which other tests cover.
    parent.retain(|line| line.starts_with("other ") || line.starts_with("subagent "));

    assert_eq!(
        parent,
        ["subagent subagent", "other user Help", "subagent Completed"]
    );
    assert_eq!(listed(&reader), [id(ONE)]);
    check_home(&reader);
}

#[test]
fn an_archived_subagent_of_an_archived_subagent_is_read_with_the_listed_session() {
    let home = tempfile::tempdir().unwrap();
    write_clocked(
        home.path(),
        "10:00:00",
        ONE,
        0,
        &[meta(ONE), turn("p1"), message("Ask"), started(HELPER)],
    );
    write_clocked(
        home.path(),
        "10:00:03",
        HELPER,
        0,
        &[
            child_meta(HELPER, ONE),
            turn("s1"),
            message("Help"),
            started(NESTED),
        ],
    );
    write_clocked(
        home.path(),
        "10:00:06",
        NESTED,
        0,
        &[child_meta(NESTED, HELPER), turn("n1"), message("Dig")],
    );
    let archived = home.path().join("archived_sessions");
    fs::create_dir(&archived).unwrap();
    for (clock, id) in [("10-00-03", HELPER), ("10-00-06", NESTED)] {
        let path = rollout_path(home.path(), clock, id);
        fs::rename(&path, archived.join(path.file_name().unwrap())).unwrap();
    }
    let reader = CodexReader::new(home.path());

    let events = read(&reader, ONE);

    let dig = anchor_of(&events, "Dig");
    assert_eq!(dig, Anchor::codex_ordinal(format!("{NESTED}/2")));
    let scope = events
        .iter()
        .find(|e| e.event.anchor.as_ref() == Some(&dig));
    assert_eq!(scope.unwrap().event.scope, Some(SubagentScope::new(NESTED)));
    assert_eq!(prompts(&events), [Some("Help"), Some("Dig")]);
    assert_eq!(listed(&reader), [id(ONE)]);
    check_home(&reader);
}

#[test]
fn a_turn_that_a_dead_process_left_open_ends_when_the_next_starts() {
    let home = tempfile::tempdir().unwrap();
    write_legacy(
        &rollout_path(home.path(), "10-00-00", ONE),
        &[
            meta(ONE),
            turn("p1"),
            said("first"),
            turn("p2"),
            said("second"),
        ],
    );
    let reader = CodexReader::new(home.path());

    assert_eq!(
        outline(&read(&reader, ONE)),
        [
            "turn",
            "user first",
            "turn Interrupted",
            "turn",
            "user second"
        ]
    );
    check_home(&reader);
}

#[test]
fn an_anchor_that_a_rollback_dropped_is_not_found_even_if_it_ended_a_kept_turn() {
    let home = tempfile::tempdir().unwrap();
    let path = rollout_path(home.path(), "10-00-00", ONE);
    let reader = CodexReader::new(home.path());
    // The second prompt, or the start of its Turn, is what ends the first Turn.
    let prompts = [
        vec![meta(ONE), said("first"), said("second")],
        vec![
            meta(ONE),
            turn("p1"),
            said("first"),
            turn("p2"),
            said("second"),
        ],
    ];
    for mut records in prompts {
        write_legacy(&path, &records);
        let before = read(&reader, ONE);
        let ended = before
            .iter()
            .find(|event| matches!(event.event.kind, EventKind::TurnFinished { .. }));
        let dropped = ended.unwrap().event.anchor.clone().unwrap();

        records.push(event(json!({"type": "thread_rolled_back", "num_turns": 1})));
        write_legacy(&path, &records);

        let after = read(&reader, ONE);
        let kept = outline(&before)[..3].to_vec();
        assert_eq!(outline(&after), kept);
        let stale = reader.read(&id(ONE), Some(&dropped));
        assert!(
            matches!(stale, Err(ReaderError::AnchorNotFound(_))),
            "{stale:?}"
        );
        check_home(&reader);
    }
}

#[test]
fn a_failed_script_is_a_failed_tool_call() {
    let home = tempfile::tempdir().unwrap();
    write_legacy(
        &rollout_path(home.path(), "10-00-00", ONE),
        &[
            meta(ONE),
            response(json!({
                "type": "custom_tool_call", "call_id": "c1", "name": "exec", "input": "throw 1",
            })),
            response(json!({
                "type": "custom_tool_call_output", "call_id": "c1",
                "output": [{"type": "input_text", "text": "Script failed\nOutput:\n"}],
            })),
        ],
    );

    assert_eq!(
        outline(&read(&CodexReader::new(home.path()), ONE)),
        ["call exec: exec", "result Failed"]
    );
}

#[test]
fn a_call_that_only_its_output_says_failed_is_a_failed_tool_call() {
    use ToolCallStatus::{Completed, Failed};
    let home = tempfile::tempdir().unwrap();
    let cases = [
        // A command that ran, in the header before what it printed.
        (
            "shell_command",
            "Exit code: 1\nWall time: 0.1 seconds\nOutput:\nboom",
            Failed,
        ),
        (
            "shell_command",
            "Exit code: 0\nWall time: 0.1 seconds\nOutput:\nExit code: 1\nOutput:\n",
            Completed,
        ),
        (
            "container.exec",
            r#"{"output":"no","metadata":{"exit_code":2}}"#,
            Failed,
        ),
        (
            "exec_command",
            "Wall time: 0.1 seconds\nProcess exited with code 2\nOutput:\n",
            Failed,
        ),
        // One that is still running.
        (
            "exec_command",
            "Wall time: 1.0 seconds\nProcess running with session ID 7\nOutput:\n",
            Completed,
        ),
        // One that didn't run, or was stopped.
        ("shell_command", "exec command rejected by user", Failed),
        (
            "shell_command",
            "`rm -rf /` rejected: blocked by policy",
            Failed,
        ),
        ("shell_command", "execution error: Io(NotFound)", Failed),
        (
            "shell_command",
            "Wall time: 2.5 seconds\naborted by user",
            Failed,
        ),
        ("exec_command", "aborted by user after 2.5s", Failed),
        ("exec_command", "exec_command failed: CreateProcess", Failed),
        (
            "exec_command",
            "exec_command failed for `ls`: CreateProcess",
            Failed,
        ),
        (
            "write_stdin",
            "write_stdin failed: Unknown process id 7",
            Failed,
        ),
        (
            "apply_patch",
            "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess.",
            Completed,
        ),
        ("apply_patch", "patch rejected by user", Failed),
        (
            "apply_patch",
            "apply_patch verification failed: no such file",
            Failed,
        ),
        // Another of Codex's own tools.
        ("wait_agent", "aborted by user after 2.5s", Failed),
        // An MCP tool can say any of this about something else.
        (
            "mcp__ci__log",
            "Exit code: 1\nWall time: 0.1 seconds\nOutput:\nboom",
            Completed,
        ),
        ("mcp__ci__log", "exec command rejected by user", Completed),
        ("mcp__ci__log", "aborted by user after 2.5s", Completed),
    ];
    let mut records = vec![meta(ONE), turn_started(), said("Go")];
    for (index, (name, output, _)) in cases.iter().enumerate() {
        let id = format!("c{index}");
        records.push(response(json!({
            "type": "function_call", "call_id": id, "name": name, "arguments": "{}",
        })));
        records.push(response(json!({
            "type": "function_call_output", "call_id": id, "output": output,
        })));
    }
    write_legacy(&rollout_path(home.path(), "10-00-00", ONE), &records);
    let reader = CodexReader::new(home.path());

    let read: Vec<ToolCallStatus> = read(&reader, ONE)
        .iter()
        .filter_map(|event| match &event.event.kind {
            EventKind::ToolCallFinished { status, .. } => Some(*status),
            _ => None,
        })
        .collect();

    assert_eq!(read.len(), cases.len());
    for ((name, output, expected), status) in cases.iter().zip(read) {
        assert_eq!(status, *expected, "{name}: {output}");
    }
    check_home(&reader);
}

/// What Codex records of a command that the user ran with `!`: the command, which older
/// versions leave out, and what the model is told of it.
fn shell_command(command: &str) -> [(&'static str, Value); 2] {
    let item = json!({
        "type": "CommandExecution", "id": command, "source": "user_shell",
        "command": [command], "status": "failed", "aggregated_output": "not a git repository\n",
    });
    let text = format!("<user_shell_command>\n<command>\n{command}\n</command>");
    [
        event(json!({"type": "item_completed", "item": item})),
        response(json!({
            "type": "message", "role": "user", "content": [{"type": "input_text", "text": text}],
        })),
    ]
}

#[test]
fn a_shell_command_the_user_ran_outside_a_turn_starts_none() {
    let home = tempfile::tempdir().unwrap();
    let [idle, idle_told] = shell_command("git status");
    let [in_turn, in_turn_told] = shell_command("ls");
    let [dead, dead_told] = shell_command("top");
    let [last, _] = shell_command("pwd");
    write_paginated(
        &rollout_path(home.path(), "10-00-00", ONE),
        0,
        &[
            meta(ONE),
            turn("u1"),
            idle,
            idle_told,
            turn_completed(),
            turn("p1"),
            message("first"),
            in_turn,
            in_turn_told,
            turn_completed(),
            // Codex died before it ended this one.
            turn("u2"),
            dead,
            dead_told,
            // The user sent this while the command still ran.
            turn("u3"),
            last.clone(),
            message("second"),
            turn_completed(),
            turn("u4"),
            last,
        ],
    );
    let reader = CodexReader::new(home.path());

    assert_eq!(
        outline(&read(&reader, ONE)),
        [
            "call user_shell: git status",
            "result Failed",
            "turn",
            "user first",
            "call user_shell: ls",
            "result Failed",
            "turn Completed",
            "call user_shell: top",
            "result Failed",
            "call user_shell: pwd",
            "result Failed",
            "turn",
            "user second",
            "turn Completed",
            "call user_shell: pwd",
            "result Failed",
        ]
    );
    check_home(&reader);
}

#[test]
fn a_rollback_counts_messages_and_not_shell_commands_or_compactions() {
    let home = tempfile::tempdir().unwrap();
    let [_, told] = shell_command("git status");
    let compacted = || ("compacted", json!({"message": "A summary"}));
    let mut records = vec![
        meta(ONE),
        turn("p1"),
        said("first"),
        turn_completed(),
        turn("c1"),
        compacted(),
        event(json!({"type": "context_compacted"})),
        turn_completed(),
        turn("p2"),
        said("second"),
        replied("Done"),
        turn_completed(),
        turn("u1"),
        told,
        turn_completed(),
        turn("c2"),
        compacted(),
        turn_completed(),
    ];
    let path = rollout_path(home.path(), "10-00-00", ONE);
    write_legacy(&path, &records);
    let reader = CodexReader::new(home.path());

    let first = [
        "turn",
        "user first",
        "turn Completed",
        "turn",
        "turn Completed",
    ];
    let second = [
        "turn",
        "user second",
        "assistant Done",
        "turn Completed",
        "turn",
        "turn Completed",
    ];
    assert_eq!(
        outline(&read(&reader, ONE)),
        [&first[..], &second[..]].concat()
    );
    check_home(&reader);

    records.push(event(json!({"type": "thread_rolled_back", "num_turns": 1})));
    write_legacy(&path, &records);
    assert_eq!(outline(&read(&reader, ONE)), first);
    check_home(&reader);

    // Rolling back past the compaction drops what came before it too.
    records.pop();
    records.push(event(json!({"type": "thread_rolled_back", "num_turns": 2})));
    write_legacy(&path, &records);
    assert_eq!(read(&reader, ONE), []);
    check_home(&reader);
}

#[test]
fn a_message_sent_in_the_middle_of_a_turn_joins_it() {
    let home = tempfile::tempdir().unwrap();
    let mut records = vec![
        meta(ONE),
        turn("p1"),
        said("first"),
        replied("Working"),
        said("also"),
        replied("Done"),
        turn_completed(),
    ];
    let path = rollout_path(home.path(), "10-00-00", ONE);
    write_legacy(&path, &records);
    let reader = CodexReader::new(home.path());

    assert_eq!(
        outline(&read(&reader, ONE)),
        [
            "turn",
            "user first",
            "assistant Working",
            "user also",
            "assistant Done",
            "turn Completed",
        ]
    );
    check_home(&reader);

    // Codex can roll back to before that message, which leaves the start of the Turn.
    records.push(event(json!({"type": "thread_rolled_back", "num_turns": 1})));
    write_legacy(&path, &records);
    assert_eq!(
        outline(&read(&reader, ONE)),
        [
            "turn",
            "user first",
            "assistant Working",
            "turn Interrupted"
        ]
    );
    check_home(&reader);
}

#[test]
fn messages_start_the_turns_of_a_rollout_from_before_codex_recorded_them() {
    let home = tempfile::tempdir().unwrap();
    let mut records = vec![
        meta(ONE),
        said("first"),
        replied("One"),
        said("second"),
        event(json!({"type": "turn_aborted", "reason": "interrupted"})),
        said("third"),
        replied("Three"),
    ];
    let path = rollout_path(home.path(), "10-00-00", ONE);
    write_legacy(&path, &records);
    let reader = CodexReader::new(home.path());

    let two = [
        "turn",
        "user first",
        "assistant One",
        "turn Completed",
        "turn",
        "user second",
        "turn Interrupted",
    ];
    let third = ["turn", "user third", "assistant Three"];
    assert_eq!(
        outline(&read(&reader, ONE)),
        [&two[..], &third[..]].concat()
    );
    check_home(&reader);

    // A later Codex goes on with the session, and records its Turns.
    records.extend([turn("p4"), said("fourth"), turn_completed()]);
    write_legacy(&path, &records);
    let fourth = ["turn Completed", "turn", "user fourth", "turn Completed"];
    assert_eq!(
        outline(&read(&reader, ONE)),
        [&two[..], &third[..], &fourth[..]].concat()
    );
    check_home(&reader);

    records.push(event(json!({"type": "thread_rolled_back", "num_turns": 2})));
    write_legacy(&path, &records);
    assert_eq!(outline(&read(&reader, ONE)), two);
    check_home(&reader);
}

#[test]
fn recorded_events_match() {
    let update = std::env::var("UPDATE_HARNESS_EVENTS").ok();
    let mut versions = 0;
    for entry in fs::read_dir(fixtures()).unwrap() {
        let dir = entry.unwrap().path();
        let version = dir.file_name().unwrap().to_str().unwrap().to_owned();
        let reader = CodexReader::new(dir.join("session"));
        // The recording's first session is the oldest one without a parent.
        let mut sessions = reader.discover().unwrap();
        sessions.sort_by_key(|session| session.created_at);
        let first = sessions.iter().find(|s| s.parent.is_none()).unwrap();
        let events: String = reader
            .read(&first.session_id, None)
            .unwrap()
            .iter()
            .map(|event| serde_json::to_string(event).unwrap() + "\n")
            .collect();

        let pinned = dir.join("session.events.jsonl");
        if update.as_deref() == Some(&format!("{version}/session")) {
            fs::write(&pinned, &events).unwrap();
        }
        assert_eq!(events, fs::read_to_string(&pinned).unwrap(), "{version}");
        versions += 1;
    }
    assert!(versions >= 1);
}

#[test]
fn strips_trailing_stead_instructions_from_user_messages() {
    let wrapped =
        stead_harness::instructions::wrap_prompt_block(&stead_harness::instructions::build());
    let home = tempfile::tempdir().unwrap();
    let path = rollout_path(home.path(), "10-00-00", ONE);
    write_legacy(
        &path,
        &[
            meta(ONE),
            event(json!({
                "type": "user_message",
                "message": format!("Legacy prompt\n\n{wrapped}"),
                "images": [],
                "local_images": ["/work/img.png"],
            })),
            event(json!({
                "type": "item_completed",
                "item": {
                    "type": "UserMessage",
                    "id": "u-2",
                    "content": [
                        {"type": "text", "text": "Modern prompt"},
                        {"type": "local_image", "path": "/work/shot.png"},
                        {"type": "text", "text": wrapped},
                    ]
                }
            })),
        ],
    );
    let reader = CodexReader::new(home.path());
    let messages: Vec<_> = read(&reader, ONE)
        .into_iter()
        .filter_map(|ev| match ev.event.kind {
            EventKind::UserMessage { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(
        messages,
        vec![
            vec![
                ContentBlock::text("Legacy prompt"),
                ContentBlock::attachment(stead_harness::Attachment::path("/work/img.png")),
            ],
            vec![
                ContentBlock::text("Modern prompt"),
                ContentBlock::attachment(stead_harness::Attachment::path("/work/shot.png")),
            ],
        ]
    );
}
