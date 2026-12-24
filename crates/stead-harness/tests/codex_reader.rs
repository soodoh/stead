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
                EventKind::TurnStarted => "turn".to_owned(),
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

    assert_eq!(outline(&read(&reader, ONE)), ["user kept", "user after"]);
    assert_eq!(reader.discover().unwrap().len(), 1);
    check_home(&reader);

    // Codex can archive the rollout that a session continues.
    fs::create_dir(home.path().join("archived_sessions")).unwrap();
    let archived = home
        .path()
        .join("archived_sessions")
        .join(original.file_name().unwrap());
    fs::rename(&original, &archived).unwrap();
    assert_eq!(outline(&read(&reader, ONE)), ["user kept", "user after"]);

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
    assert_eq!(outline(&rest), ["user after"]);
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
    assert_eq!(outline(&own), ["user own"]);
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
    assert_eq!(outline(&own), ["user own kept", "user own after"]);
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

#[test]
fn a_revert_takes_the_subagent_of_a_discarded_turn_with_it() {
    let home = tempfile::tempdir().unwrap();
    write_legacy(&rollout_path(home.path(), "10-00-00", ONE), &[meta(ONE)]);
    write_legacy(
        &rollout_path(home.path(), "11-00-00", &format!("{ONE}_{TWO}")),
        &[meta(ONE)],
    );
    let helper = "01a00000-0000-7000-8000-000000000003";
    let (kind, mut payload) = subagent_meta();
    payload["id"] = json!(helper);
    write_legacy(
        &rollout_path(home.path(), "10-00-04", helper),
        &[(kind, payload), turn("s1"), said("Help")],
    );

    let reader = CodexReader::new(home.path());
    assert_eq!(read(&reader, ONE), []);
    assert_eq!(listed(&reader), [id(ONE)]);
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
fn a_failed_script_and_the_users_own_command_are_tool_calls() {
    let home = tempfile::tempdir().unwrap();
    let command = json!({
        "type": "CommandExecution", "id": "u1", "source": "user_shell",
        "command": ["/bin/bash", "-lc", "git status"], "status": "failed",
        "aggregated_output": "not a git repository\n",
    });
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
            event(json!({"type": "item_completed", "item": command})),
        ],
    );

    assert_eq!(
        outline(&read(&CodexReader::new(home.path()), ONE)),
        [
            "call exec: exec",
            "result Failed",
            "call user_shell: /bin/bash -lc git status",
            "result Failed",
        ]
    );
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
