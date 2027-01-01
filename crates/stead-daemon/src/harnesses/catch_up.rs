//! External-writer detection and catch-up.
//!
//! Before every Turn and when a View of a Thread opens, Steady asks the session reader whether
//! the Thread's current Harness session grew past its last anchor. When it did, Steady imports
//! the new records into the Thread log as [`Origin::External`](stead_protocol::thread_log::Origin::External)
//! preceded by an [`ItemKind::ExternalCatchUp`](stead_protocol::thread_log::ItemKind::ExternalCatchUp)
//! item, advances the session's last anchor, clears any queued Rewind commands or pending Claude
//! Rewind cut so the next Turn doesn't cut the imported Turns away, and marks any running headless
//! process stale so its runner replaces it at once without waiting for Background work.
//!
//! Sessions that another program moved to (such as Claude `/clear` or `/branch`, or pi `/new` or
//! `/fork`) are never followed: Steady checks only the current session id. Turns that Steady's
//! own live Harness process started itself (such as finished Background work or a scheduled
//! wake-up) arrive on the live wire and are not external.

use rusqlite::Connection;
use stead_harness::{Anchor, EventKind, GrowthCheck, NativeSessionId, ReaderError, SessionEvent};
use stead_protocol::thread_log::ThreadId;

use super::ingest::Ids;
use crate::attachments::AttachmentFiles;
use crate::connections::Clock;
use crate::database::thread_log::{self, NewEntry};
use crate::database::{Database, harness_sessions, outbox, threads};
use crate::mapper;
use crate::profile::{ContinuationKey, ProfileSource};

/// Whether checking a Thread's current Harness session found and recorded external writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatchUpOutcome {
    /// Nothing was imported: the Thread has no readable session or anchor, is in a Turn, is
    /// leaving its session, hasn't grown, or couldn't be read.
    NoChange,
    /// External records were imported into the Thread log, or the session's last anchor advanced
    /// past records that produced no items.
    CaughtUp,
}

/// What a read-only snapshot needs to check for external writes without holding the write lock.
struct Snapshot {
    session_index: u32,
    native_id: NativeSessionId,
    last_anchor: Anchor,
    continuation_key: Option<ContinuationKey>,
    profile: String,
    has_process: bool,
}

/// Checks whether `thread_id`'s current Harness session grew past its last anchor and, if so,
/// imports the new records and marks any running headless process stale.
///
/// File I/O runs outside SQLite transactions; the final write transaction re-verifies that the
/// Thread is still on the same session, at the same anchor, and between Turns before committing.
pub fn check_thread(
    database: &Database,
    attachment_files: &AttachmentFiles,
    profiles: &ProfileSource,
    clock: &Clock,
    thread_id: &ThreadId,
) -> rusqlite::Result<CatchUpOutcome> {
    let Some(snapshot) = database.read(|connection| read_snapshot(connection, thread_id))? else {
        return Ok(CatchUpOutcome::NoChange);
    };
    let current_profiles = profiles.current();
    let key = snapshot
        .continuation_key
        .clone()
        .unwrap_or_else(|| current_profiles.first_continuation_key());
    let Some(reader) = current_profiles.growth_reader(&key, &snapshot.profile) else {
        return Ok(CatchUpOutcome::NoChange);
    };

    let mut events = match read_growth(database, thread_id, &snapshot, &*reader)? {
        GrowthRead::None => return Ok(CatchUpOutcome::NoChange),
        GrowthRead::RepairAnchor(repaired) => {
            repair_last_anchor(database, thread_id, &snapshot, &repaired)?;
            return Ok(CatchUpOutcome::NoChange);
        }
        GrowthRead::Events(events) => events,
    };
    if events.is_empty() {
        return Ok(CatchUpOutcome::NoChange);
    }
    if snapshot.has_process && is_harness_initiated(&events) {
        return Ok(CatchUpOutcome::NoChange);
    }

    let now = (clock)();
    let with_images = events.iter_mut().map(|event| &mut event.event);
    let images = attachment_files.store_tool_images(with_images, now)?;
    let thread_id = thread_id.clone();
    let expected_index = snapshot.session_index;
    let expected_native_id = snapshot.native_id;
    let expected_anchor = snapshot.last_anchor;
    database.write(move |tx| {
        if threads::get(tx, &thread_id)?.is_none()
            || threads::next_session(tx, &thread_id)?.is_some()
        {
            return Ok(CatchUpOutcome::NoChange);
        }
        let Some(session) = harness_sessions::current_optional(tx, &thread_id)? else {
            return Ok(CatchUpOutcome::NoChange);
        };
        if session.index != expected_index
            || session.native_id.as_ref() != Some(&expected_native_id)
            || session.last_anchor.as_ref() != Some(&expected_anchor)
        {
            return Ok(CatchUpOutcome::NoChange);
        }
        let state = harness_sessions::mapping(tx, &thread_id)?;
        let waiting = outbox::accepted(tx, &thread_id)?;
        if !state.is_between_turns(&waiting) {
            return Ok(CatchUpOutcome::NoChange);
        }
        if session.process.is_some() && is_harness_initiated(&events) {
            return Ok(CatchUpOutcome::NoChange);
        }

        let mut ids = Ids::new(now);
        let mapped = mapper::map_external_events(state, &events, &images, now, || ids.next());
        ids.check()?;
        let has_entries = !mapped.entries.is_empty();
        let Some(new_anchor) = &mapped.last_anchor else {
            if has_entries {
                tracing::warn!(
                    %thread_id,
                    native_id = %expected_native_id,
                    "skipping external catch-up batch with no advancing anchor"
                );
            }
            return Ok(CatchUpOutcome::NoChange);
        };
        if new_anchor == &expected_anchor {
            if has_entries {
                tracing::warn!(
                    %thread_id,
                    native_id = %expected_native_id,
                    anchor = %expected_anchor.value,
                    "skipping external catch-up batch whose anchor did not advance"
                );
            }
            return Ok(CatchUpOutcome::NoChange);
        }
        for entry in mapped.entries {
            let new_entry = NewEntry {
                timestamp: entry.timestamp,
                turn_id: entry.turn_id,
                body: entry.body,
            };
            thread_log::append(tx, &thread_id, new_entry)?;
        }
        harness_sessions::set_last_anchor(tx, &thread_id, new_anchor)?;
        if has_entries {
            outbox::remove_rewinds(tx, &thread_id)?;
            harness_sessions::set_suggested_reply(tx, &thread_id, None)?;
            harness_sessions::set_instructions_fingerprint(tx, &thread_id, None)?;
            if session.pending_rewind.is_some() {
                harness_sessions::set_pending_rewind(tx, &thread_id, None)?;
            }
            if session.process.is_some() {
                harness_sessions::mark_process_stale(tx, &thread_id)?;
            }
        }
        harness_sessions::set_mapping(tx, &thread_id, &mapped.state)?;
        if has_entries {
            crate::threads::index::publish(tx, &thread_id, &current_profiles, now)?;
        }
        Ok(CatchUpOutcome::CaughtUp)
    })
}

fn read_snapshot(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<Snapshot>> {
    let Some(thread) = threads::get(connection, thread_id)? else {
        return Ok(None);
    };
    if threads::next_session(connection, thread_id)?.is_some() {
        return Ok(None);
    }
    let Some(session) = harness_sessions::current_optional(connection, thread_id)? else {
        return Ok(None);
    };
    let (Some(native_id), Some(last_anchor)) = (session.native_id, session.last_anchor) else {
        return Ok(None);
    };
    let mapping = harness_sessions::mapping(connection, thread_id)?;
    let waiting = outbox::accepted(connection, thread_id)?;
    if !mapping.is_between_turns(&waiting) {
        return Ok(None);
    }
    Ok(Some(Snapshot {
        session_index: session.index,
        native_id,
        last_anchor,
        continuation_key: session.continuation_key,
        profile: thread.profile,
        has_process: session.process.is_some(),
    }))
}

/// Outcome of reading a session for growth past `snapshot.last_anchor`.
enum GrowthRead {
    /// No new events and no anchor repair needed.
    None,
    /// `last_anchor` was truncated away with no new events after the remaining known records;
    /// heal `last_anchor` to the last surviving known anchor so future checks don't re-scan.
    RepairAnchor(Anchor),
    /// New events to import.
    Events(Vec<SessionEvent>),
}

/// Repairs `harness_sessions.last_anchor` after truncation removed the previous anchor without
/// adding new events, leaving `pending_rewind`, running processes, and the Thread log untouched.
fn repair_last_anchor(
    database: &Database,
    thread_id: &ThreadId,
    snapshot: &Snapshot,
    repaired: &Anchor,
) -> rusqlite::Result<()> {
    if repaired == &snapshot.last_anchor {
        return Ok(());
    }
    let thread_id = thread_id.clone();
    let expected_index = snapshot.session_index;
    let expected_native_id = snapshot.native_id.clone();
    let expected_anchor = snapshot.last_anchor.clone();
    let repaired = repaired.clone();
    database.write(move |tx| {
        if threads::get(tx, &thread_id)?.is_none()
            || threads::next_session(tx, &thread_id)?.is_some()
        {
            return Ok(());
        }
        let Some(session) = harness_sessions::current_optional(tx, &thread_id)? else {
            return Ok(());
        };
        if session.index != expected_index
            || session.native_id.as_ref() != Some(&expected_native_id)
            || session.last_anchor.as_ref() != Some(&expected_anchor)
        {
            return Ok(());
        }
        let state = harness_sessions::mapping(tx, &thread_id)?;
        let waiting = outbox::accepted(tx, &thread_id)?;
        if !state.is_between_turns(&waiting) {
            return Ok(());
        }
        harness_sessions::set_last_anchor(tx, &thread_id, &repaired)?;
        harness_sessions::set_instructions_fingerprint(tx, &thread_id, None)
    })
}

/// Reads any events added to the session past `snapshot.last_anchor`, falling back to a full
/// session read if the anchor was truncated away.
fn read_growth(
    database: &Database,
    thread_id: &ThreadId,
    snapshot: &Snapshot,
    reader: &dyn GrowthCheck,
) -> rusqlite::Result<GrowthRead> {
    let read = match reader.has_grown(&snapshot.native_id, &snapshot.last_anchor) {
        Ok(false) => return Ok(GrowthRead::None),
        Ok(true) => reader.read(&snapshot.native_id, Some(&snapshot.last_anchor)),
        Err(error) => Err(error),
    };
    match read {
        Ok(events) if events.is_empty() => Ok(GrowthRead::None),
        Ok(events) => Ok(GrowthRead::Events(events)),
        Err(ReaderError::AnchorNotFound(_)) => {
            read_after_truncation(database, thread_id, snapshot, reader)
        }
        Err(error) => {
            log_reader_error(thread_id, &snapshot.native_id, &error);
            Ok(GrowthRead::None)
        }
    }
}

/// Falls back to reading the whole session when the last known anchor is no longer present (for
/// example after Claude truncated the transcript in place), skipping through the last event whose
/// anchor is already recorded in the Thread log for this session.
fn read_after_truncation(
    database: &Database,
    thread_id: &ThreadId,
    snapshot: &Snapshot,
    reader: &dyn GrowthCheck,
) -> rusqlite::Result<GrowthRead> {
    let native_id = &snapshot.native_id;
    tracing::warn!(
        %thread_id,
        %native_id,
        "last session anchor is no longer in Harness storage; reading full session for catch-up"
    );
    let all = match reader.read(native_id, None) {
        Ok(events) => events,
        Err(error) => {
            log_reader_error(thread_id, native_id, &error);
            return Ok(GrowthRead::None);
        }
    };
    if all.is_empty() {
        return Ok(GrowthRead::None);
    }
    let known = database.read(|connection| {
        thread_log::session_anchors(connection, thread_id, snapshot.session_index)
    })?;
    let last_known = all.iter().rposition(|se| {
        se.event.scope.is_none()
            && se
                .event
                .anchor
                .as_ref()
                .is_some_and(|anchor| known.contains(&anchor.value))
    });
    let remaining_anchor = last_known.and_then(|idx| all[idx].event.anchor.clone());
    let start = last_known.map_or(0, |idx| idx + 1);
    let new_events: Vec<SessionEvent> = all.into_iter().skip(start).collect();
    if !new_events.is_empty() {
        Ok(GrowthRead::Events(new_events))
    } else if let Some(anchor) = remaining_anchor {
        Ok(GrowthRead::RepairAnchor(anchor))
    } else {
        Ok(GrowthRead::None)
    }
}

/// Whether events read from storage while Steady's own Harness process is alive represent Turn or
/// Subagent work the Harness started itself rather than an external user prompt.
///
/// Readers such as `PiReader` emit `TurnStarted { cause: TurnCause::Message }` even for Turns
/// with no user message, so an external prompt is identified by an unscoped `UserMessage` event.
fn is_harness_initiated(events: &[SessionEvent]) -> bool {
    let has_external_prompt = events.iter().any(|se| {
        se.event.scope.is_none() && matches!(se.event.kind, EventKind::UserMessage { .. })
    });
    if has_external_prompt {
        return false;
    }
    events.iter().any(|se| {
        se.event.scope.is_none()
            && matches!(
                se.event.kind,
                EventKind::TurnStarted { .. }
                    | EventKind::AssistantMessageStarted { .. }
                    | EventKind::ReasoningStarted { .. }
                    | EventKind::ToolCallStarted { .. }
                    | EventKind::SubagentStarted { .. }
                    | EventKind::SubagentFinished { .. }
            )
    })
}

fn log_reader_error(thread_id: &ThreadId, native_id: &NativeSessionId, error: &ReaderError) {
    match error {
        ReaderError::SessionNotFound(_) => {
            tracing::debug!(%thread_id, %native_id, %error, "Harness session file not on disk");
        }
        _ => {
            tracing::warn!(%thread_id, %native_id, %error, "cannot check Harness session for external writes");
        }
    }
}

#[cfg(test)]
mod tests {
    use stead_harness::{ContentBlock, Event, MessageId, TurnCause};

    use super::*;

    fn unscoped(kind: EventKind) -> SessionEvent {
        SessionEvent {
            event: Event {
                scope: None,
                anchor: None,
                kind,
            },
            timestamp: None,
        }
    }

    #[test]
    fn harness_initiated_distinguishes_self_started_turns_from_external_prompts() {
        // Claude background-work completion without a user prompt.
        assert!(is_harness_initiated(&[
            unscoped(EventKind::TurnStarted {
                cause: TurnCause::BackgroundWork {
                    finished: Vec::new(),
                },
            }),
            unscoped(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("m-1"),
            }),
        ]));

        // pi extension/self-started Turn: PiReader emits `TurnCause::Message` with no UserMessage.
        assert!(is_harness_initiated(&[
            unscoped(EventKind::TurnStarted {
                cause: TurnCause::Message,
            }),
            unscoped(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("m-1"),
            }),
        ]));

        // External prompt in Claude or pi always includes an unscoped UserMessage.
        assert!(!is_harness_initiated(&[
            unscoped(EventKind::TurnStarted {
                cause: TurnCause::Message,
            }),
            unscoped(EventKind::UserMessage {
                command_id: None,
                content: vec![ContentBlock::text("hello from terminal")],
            }),
            unscoped(EventKind::AssistantMessageStarted {
                message_id: MessageId::new("m-1"),
            }),
        ]));

        // Metadata-only events are not treated as harness-initiated Turns.
        assert!(!is_harness_initiated(&[unscoped(
            EventKind::TitleChanged {
                title: "Renamed".to_owned(),
            }
        )]));
    }

    #[test]
    fn external_catch_up_purges_queued_rewind_commands_and_marks_process_stale() {
        use std::collections::BTreeMap;
        use std::fs;
        use std::sync::Arc;

        use serde_json::json;
        use stead_harness::{
            Adapter, ClaudeAdapter, Command, CommandBody, CommandId, HeadlessSession, PiAdapter,
        };
        use stead_holder::paths::{HolderId, HolderPaths};
        use stead_protocol::Timestamp;
        use stead_protocol::thread::{AccessLevel, Thread, ThreadState};

        use crate::database::MIGRATIONS;
        use crate::database::harness_sessions::SessionProcess;
        use crate::database::holders::{self, Holder, HolderKind, HolderOwner, HolderState};
        use crate::mapper::SessionUpdate;
        use crate::settings::files::SettingsFiles;
        use crate::settings::registry;
        use crate::settings::watch::Watcher;

        let dir = std::env::temp_dir().join(format!(
            "stead-catch-up-rewind-{}",
            crate::random::uuid().unwrap()
        ));
        let pi_home = dir.join("pi-home");
        let claude_home = dir.join("claude-home");
        fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("steady.toml");
        fs::write(
            &config_path,
            format!(
                "[profiles.pi]\nharness = \"pi\"\nhome = \"{}\"\n\n[profiles.claude]\nharness = \"claude\"\nhome = \"{}\"\n",
                pi_home.display(),
                claude_home.display()
            ),
        )
        .unwrap();

        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let db = Arc::new(db);
        let attachment_files = AttachmentFiles::new(Arc::clone(&db)).unwrap();
        let files = Arc::new(SettingsFiles::new(
            config_path,
            dir.join("secrets.json"),
            registry(),
        ));
        let watcher = Watcher::start(Arc::clone(&files), |_| ()).unwrap();
        let profile_source = ProfileSource {
            settings: watcher.settings().clone(),
            files,
            variables: Arc::new(|name| (name == "HOME").then(|| "/home/dev".into())),
        };
        let now = Timestamp::from_unix_millis(10).unwrap();
        let clock: Clock = Arc::new(move || now);
        let profiles = profile_source.current();

        // 1. pi: queued `RewindTo(e1)` is superseded when external catch-up imports Turn 3 (`e3`).
        let pi_thread_id = ThreadId::new("t-catch-up-pi");
        let pi_session_id = NativeSessionId::new("pi-sess-1");
        let pi_session_file = pi_home
            .join("sessions/--work--")
            .join(format!("2026-12-24T00-00-00-000Z_{}.jsonl", pi_session_id));
        fs::create_dir_all(pi_session_file.parent().unwrap()).unwrap();
        let pi_lines = [
            json!({
                "type": "session",
                "version": 3,
                "id": pi_session_id.as_str(),
                "timestamp": "2026-12-24T10:00:00.000Z",
                "cwd": "/",
            }),
            json!({
                "type": "message",
                "id": "e1",
                "parentId": null,
                "timestamp": "2026-12-24T10:00:01.000Z",
                "message": { "role": "user", "content": "One", "timestamp": 1 },
            }),
            json!({
                "type": "message",
                "id": "e2",
                "parentId": "e1",
                "timestamp": "2026-12-24T10:00:02.000Z",
                "message": { "role": "user", "content": "Two", "timestamp": 2 },
            }),
            json!({
                "type": "message",
                "id": "e3",
                "parentId": "e2",
                "timestamp": "2026-12-24T10:00:03.000Z",
                "message": { "role": "user", "content": "External three", "timestamp": 3 },
            }),
        ];
        fs::write(
            &pi_session_file,
            pi_lines
                .iter()
                .map(|v| format!("{v}\n"))
                .collect::<String>(),
        )
        .unwrap();

        let pi_profile = profiles.find("pi").unwrap();
        let pi_key = profiles.continuation_key(&pi_profile);
        let pi_holder_id = HolderId::new("01JFQ0000000000000000000P1").unwrap();
        let pi_state = PiAdapter::new(HeadlessSession::Resume {
            session_id: pi_session_id.clone(),
        })
        .save_state()
        .unwrap();
        db.write({
            let thread_id = pi_thread_id.clone();
            let holder_id = pi_holder_id.clone();
            let native_id = pi_session_id.clone();
            let paths = HolderPaths::from_dirs(&dir, &dir, &holder_id);
            move |tx| {
                threads::create(
                    tx,
                    &Thread {
                        id: thread_id.clone(),
                        project_id: None,
                        cwd: "/".to_owned(),
                        title: None,
                        state: ThreadState::Idle,
                        profile: "pi".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: None,
                    },
                    now,
                )?;
                harness_sessions::create_first(tx, &thread_id)?;
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    },
                )?;
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&native_id),
                    &pi_key,
                    &SessionProcess {
                        holder_id,
                        adapter_state: pi_state,
                        runs_with: None,
                        stale: false,
                        replace_now: false,
                    },
                )?;
                harness_sessions::report(
                    tx,
                    &thread_id,
                    &SessionUpdate {
                        native_session_id: native_id,
                        harness_version: None,
                        capabilities: stead_harness::Capabilities::default(),
                    },
                )?;
                harness_sessions::set_resumable(tx, &thread_id)?;
                harness_sessions::set_last_anchor(tx, &thread_id, &Anchor::pi_entry_id("e2"))?;
                outbox::push(
                    tx,
                    &thread_id,
                    &Command::new(
                        CommandId::new("cmd-pi-rewind"),
                        CommandBody::RewindTo {
                            anchor: Anchor::pi_entry_id("e1"),
                        },
                    ),
                )?;
                Ok(())
            }
        })
        .unwrap();

        let pi_outcome = check_thread(
            &db,
            &attachment_files,
            &profile_source,
            &clock,
            &pi_thread_id,
        )
        .unwrap();
        assert_eq!(pi_outcome, CatchUpOutcome::CaughtUp);
        let pi_session = db
            .read(|conn| harness_sessions::current(conn, &pi_thread_id))
            .unwrap();
        assert!(pi_session.process.as_ref().unwrap().stale);
        assert_eq!(pi_session.last_anchor, Some(Anchor::pi_entry_id("e3")));
        assert!(
            db.read(|conn| outbox::unsent(conn, &pi_thread_id))
                .unwrap()
                .is_empty(),
            "external catch-up must purge queued pi RewindTo commands"
        );

        // 2. claude: external catch-up clears `pending_rewind`, purges queued `RewindTo(a1)`, and
        //    marks the running process stale.
        let claude_thread_id = ThreadId::new("t-catch-up-claude");
        let claude_session_id = NativeSessionId::new("claude-sess-1");
        let claude_file = claude_home
            .join("projects/-work")
            .join(format!("{}.jsonl", claude_session_id));
        fs::create_dir_all(claude_file.parent().unwrap()).unwrap();
        let claude_lines = [
            json!({
                "type": "user",
                "uuid": "u1",
                "parentUuid": null,
                "timestamp": "2026-12-24T10:00:01.000Z",
                "sessionId": claude_session_id.as_str(),
                "cwd": "/",
                "isSidechain": false,
                "version": "2.1.348",
                "message": { "role": "user", "content": "One" },
            }),
            json!({
                "type": "assistant",
                "uuid": "a1",
                "parentUuid": "u1",
                "timestamp": "2026-12-24T10:00:02.000Z",
                "sessionId": claude_session_id.as_str(),
                "cwd": "/",
                "isSidechain": false,
                "version": "2.1.348",
                "message": {
                    "id": "msg_1",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{ "type": "text", "text": "Reply 1" }],
                    "stop_reason": "end_turn",
                },
            }),
            json!({
                "type": "user",
                "uuid": "u3",
                "parentUuid": "a1",
                "timestamp": "2026-12-24T10:00:03.000Z",
                "sessionId": claude_session_id.as_str(),
                "cwd": "/",
                "isSidechain": false,
                "version": "2.1.348",
                "message": { "role": "user", "content": "External prompt" },
            }),
        ];
        fs::write(
            &claude_file,
            claude_lines
                .iter()
                .map(|v| format!("{v}\n"))
                .collect::<String>(),
        )
        .unwrap();

        let claude_profile = profiles.find("claude").unwrap();
        let claude_key = profiles.continuation_key(&claude_profile);
        let claude_holder_id = HolderId::new("01JFQ0000000000000000000C1").unwrap();
        let claude_state = ClaudeAdapter::new(claude_session_id.clone())
            .save_state()
            .unwrap();
        db.write({
            let thread_id = claude_thread_id.clone();
            let holder_id = claude_holder_id.clone();
            let native_id = claude_session_id.clone();
            let profiles = profile_source.current();
            let paths = HolderPaths::from_dirs(&dir, &dir, &holder_id);
            move |tx| {
                threads::create(
                    tx,
                    &Thread {
                        id: thread_id.clone(),
                        project_id: None,
                        cwd: "/".to_owned(),
                        title: None,
                        state: ThreadState::Idle,
                        profile: "claude".to_owned(),
                        model: None,
                        effort: None,
                        model_options: BTreeMap::new(),
                        access_level: AccessLevel::FullAccess,
                        plan_mode: false,
                        parent: None,
                    },
                    now,
                )?;
                harness_sessions::create_first(tx, &thread_id)?;
                holders::insert(
                    tx,
                    &Holder {
                        id: holder_id.clone(),
                        kind: HolderKind::Pipe,
                        owner: HolderOwner::Thread(thread_id.clone()),
                        paths,
                        pid: None,
                        protocol_version: None,
                        state: HolderState::Running,
                        cursor: 0,
                    },
                )?;
                harness_sessions::start_process(
                    tx,
                    &thread_id,
                    Some(&native_id),
                    &claude_key,
                    &SessionProcess {
                        holder_id,
                        adapter_state: claude_state,
                        runs_with: None,
                        stale: false,
                        replace_now: false,
                    },
                )?;
                harness_sessions::report(
                    tx,
                    &thread_id,
                    &SessionUpdate {
                        native_session_id: native_id,
                        harness_version: None,
                        capabilities: stead_harness::Capabilities::default(),
                    },
                )?;
                harness_sessions::set_resumable(tx, &thread_id)?;
                harness_sessions::set_last_anchor(tx, &thread_id, &Anchor::claude_uuid("a1"))?;
                harness_sessions::set_instructions_fingerprint(
                    tx,
                    &thread_id,
                    Some("prior-stead-fingerprint"),
                )?;
                harness_sessions::set_instructions_compacted_at_seq(tx, &thread_id, Some(4))?;
                harness_sessions::set_suggested_reply(tx, &thread_id, Some("Obsolete suggestion"))?;
                crate::threads::index::publish(tx, &thread_id, &profiles, now)?;
                let before = crate::database::environment_index::get(
                    tx,
                    stead_protocol::thread::THREAD_RECORD_KIND,
                    thread_id.as_str(),
                )?
                .expect("published thread index record");
                assert_eq!(before["suggested_reply"], "Obsolete suggestion");
                harness_sessions::set_pending_rewind(
                    tx,
                    &thread_id,
                    Some(&Anchor::claude_uuid("a1")),
                )?;
                outbox::push(
                    tx,
                    &thread_id,
                    &Command::new(
                        CommandId::new("cmd-claude-rewind"),
                        CommandBody::RewindTo {
                            anchor: Anchor::claude_uuid("a1"),
                        },
                    ),
                )?;
                Ok(())
            }
        })
        .unwrap();

        let claude_outcome = check_thread(
            &db,
            &attachment_files,
            &profile_source,
            &clock,
            &claude_thread_id,
        )
        .unwrap();
        assert_eq!(claude_outcome, CatchUpOutcome::CaughtUp);
        let claude_session = db
            .read(|conn| harness_sessions::current(conn, &claude_thread_id))
            .unwrap();
        assert!(claude_session.process.as_ref().unwrap().stale);
        assert_eq!(claude_session.pending_rewind, None);
        assert_eq!(claude_session.suggested_reply, None);
        assert_eq!(
            claude_session.instructions_fingerprint, None,
            "external catch-up must invalidate Claude's snapshotted instructions fingerprint"
        );
        assert_eq!(claude_session.instructions_compacted_at_seq, None);
        let rec = db
            .read(|conn| {
                crate::database::environment_index::get(
                    conn,
                    stead_protocol::thread::THREAD_RECORD_KIND,
                    claude_thread_id.as_str(),
                )
            })
            .unwrap()
            .expect("thread index record");
        assert!(
            rec.get("suggested_reply").is_none(),
            "external catch-up must clear suggested_reply from index record: {rec}"
        );
        assert!(
            db.read(|conn| outbox::unsent(conn, &claude_thread_id))
                .unwrap()
                .is_empty(),
            "external catch-up must purge queued Claude RewindTo commands"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
