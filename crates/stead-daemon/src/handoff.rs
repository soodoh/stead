//! Handoffs: starting a Thread's next Harness session when its current one can't be continued.
//!
//! Everything that needs a Handoff comes through [`start_session`]. The session keeps that it
//! [started](SessionStart::Handoff) with one, and why. The agent gets the [`digest`] of the Thread
//! log with the message that starts the session's first Turn. Until the Harness has something to
//! resume, every process begins another native session, so the digest [is given](add_digest) again.

pub mod digest;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use rusqlite::Connection;
use stead_harness::{Command, CommandBody, ContentBlock};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{Attachment, HandoffReason, Item, ItemId, ItemKind, ThreadId};

use self::digest::Digest;
use crate::database::attachments as db_attachments;
use crate::database::harness_sessions::{self, HarnessSession, SessionStart};
use crate::database::{WriteTx, thread_log, threads};
use crate::threads::add_item;

/// Starts a Thread's next Harness session with a Handoff, and records that in the Thread log. The
/// process of its current one must have ended.
pub fn start_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    reason: HandoffReason,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let from = harness_sessions::mapping(tx, thread_id)?.session_index();
    harness_sessions::begin(tx, thread_id, SessionStart::Handoff { reason }, now)?;
    let to = harness_sessions::mapping(tx, thread_id)?.session_index();
    record_handoff(tx, thread_id, Some(from), to, reason, now)
}

/// Records the initial `handoff` item on session 0 of a Fork that falls back to a Handoff.
/// `from_session_index` is left out because the source session belongs to the parent Thread.
pub fn record_fork_handoff(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    record_handoff(tx, thread_id, None, 0, HandoffReason::Fork, now)
}

/// Falls back from a failed native Fork (whose first process exited before saving a session) to a
/// new Handoff session, leaving `from_session_index` unset because the source belongs to the
/// parent Thread.
pub fn start_fork_fallback(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    harness_sessions::begin(
        tx,
        thread_id,
        SessionStart::Handoff {
            reason: HandoffReason::Fork,
        },
        now,
    )?;
    let to = harness_sessions::mapping(tx, thread_id)?.session_index();
    record_handoff(tx, thread_id, None, to, HandoffReason::Fork, now)
}

fn record_handoff(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    from_session_index: Option<u32>,
    to_session_index: u32,
    reason: HandoffReason,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let digest = digest_of(tx, thread_id)?;
    let handoff = ItemKind::Handoff {
        from_session_index,
        to_session_index,
        reason,
        digest_tokens: digest.map_or(0, |digest| digest.tokens),
    };
    add_item(tx, thread_id, to_session_index, handoff, now)?;
    Ok(())
}

/// Starts the Harness session that a Thread was to get once the process of its current one had
/// ended, if any.
pub fn start_next_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let Some(start) = threads::next_session(tx, thread_id)? else {
        return Ok(());
    };
    threads::set_next_session(tx, thread_id, None)?;
    match start {
        SessionStart::Handoff { reason } => start_session(tx, thread_id, reason, now),
        start => harness_sessions::begin(tx, thread_id, start, now),
    }
}

/// Whether the agent is still to be given the digest that `session` started with.
pub fn is_due(session: &HarnessSession) -> bool {
    matches!(session.start, Some(SessionStart::Handoff { .. })) && !session.resumable
}

/// Puts the digest in front of the first prompt among `commands`, if it [is due](is_due). It has a
/// block of its own there.
pub fn add_digest(
    connection: &Connection,
    thread_id: &ThreadId,
    commands: &mut [Command],
) -> rusqlite::Result<()> {
    let mut prompts = commands.iter_mut().filter_map(|it| match &mut it.body {
        CommandBody::Prompt { content } => Some(content),
        _ => None,
    });
    let Some(content) = prompts.next() else {
        return Ok(());
    };
    // A prompt that the Harness refused comes back with the digest it had.
    if let [ContentBlock::Text { text }, _, ..] = content.as_slice()
        && digest::is_digest(text)
    {
        content.remove(0);
    }
    if is_due(&harness_sessions::current(connection, thread_id)?)
        && let Some(Digest { text, .. }) = digest_of(connection, thread_id)?
    {
        content.insert(0, ContentBlock::text(text));
    }
    Ok(())
}

/// The digest for a Thread's current Harness session, unless there is nothing to tell. It goes back
/// to the last kept session that started without a Handoff, such as a Fresh one, since the agent
/// is to know nothing from before that. Rewound items and messages that still wait aren't in it.
fn digest_of(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Option<Digest>> {
    let Some((_, items)) = thread_log::snapshot(connection, thread_id)? else {
        return Ok(None);
    };
    let mapping = harness_sessions::mapping(connection, thread_id)?;
    let is_waiting = |item: &stead_protocol::thread_log::Item| {
        mapping.accepted_items().any(|waiting| *waiting == item.id)
    };
    let slice = items.as_slice();
    let kept_sessions: BTreeSet<u32> = slice
        .iter()
        .filter(|item| {
            item.rewound_by.is_none()
                && item.scope.is_none()
                && !is_waiting(item)
                && matches!(
                    item.kind,
                    ItemKind::FreshSession
                        | ItemKind::UserMessage {
                            withdrawn: false,
                            ..
                        }
                        | ItemKind::AssistantMessage { .. }
                        | ItemKind::Plan { .. }
                        | ItemKind::TodoList { .. }
                        | ItemKind::ToolCall { .. }
                )
        })
        .map(|item| item.session_index)
        .collect();
    if kept_sessions.is_empty() {
        return Ok(None);
    }
    let item_sessions: BTreeMap<&ItemId, u32> = slice
        .iter()
        .map(|item| (&item.id, item.session_index))
        .collect();
    let is_rewound_past = |session_index: u32| -> bool {
        let rewound_fresh = slice.iter().any(|item| {
            item.session_index == session_index
                && item.scope.is_none()
                && item.rewound_by.is_some()
                && matches!(item.kind, ItemKind::FreshSession)
        });
        let rewound_before = slice.iter().any(|item| {
            item.rewound_by.is_none()
                && item.scope.is_none()
                && item.session_index >= session_index
                && matches!(&item.kind, ItemKind::Rewind { target_item_id, .. }
                    if item_sessions
                        .get(target_item_id)
                        .is_some_and(|&target_session| target_session < session_index))
        });
        rewound_fresh || rewound_before
    };
    let since = harness_sessions::without_handoff(connection, thread_id)?
        .into_iter()
        .filter(|&index| index == 0 || kept_sessions.contains(&index) || !is_rewound_past(index))
        .max()
        .unwrap_or(0);
    let known = slice
        .iter()
        .filter(|item| item.session_index >= since && !is_waiting(item));
    let known = known.map(|item| with_paths(connection, item));
    let known = known.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(digest::build(known.iter().map(Cow::as_ref), digest::BUDGET))
}

/// `item` with the paths of the files that Steady stores for it, for the agent to read them.
fn with_paths<'a>(connection: &Connection, item: &'a Item) -> rusqlite::Result<Cow<'a, Item>> {
    let is_stored = |attachment: &Attachment| matches!(attachment, Attachment::Content(_));
    if !matches!(&item.kind, ItemKind::UserMessage { attachments, .. }
        if attachments.iter().any(is_stored))
    {
        return Ok(Cow::Borrowed(item));
    }
    let mut item = item.clone();
    if let ItemKind::UserMessage { attachments, .. } = &mut item.kind {
        for attachment in attachments {
            if let Attachment::Content(stored) = attachment
                && let Some(path) = db_attachments::path(connection, &stored.content_ref)?
            {
                let path = path.to_string_lossy().into_owned();
                *attachment = Attachment::Path { path };
            }
        }
    }
    Ok(Cow::Owned(item))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
    use stead_protocol::thread_log::{
        EntryBody, Item, ItemId, ItemKind, NoticeLevel, Origin, Patch, RewindId, SubagentId, TurnId,
    };

    use super::*;
    use crate::database::thread_log::NewEntry;
    use crate::database::{Database, MIGRATIONS};

    fn create_entry(
        now: Timestamp,
        turn_id: Option<&str>,
        id: &str,
        session_index: u32,
        scope: Option<&str>,
        kind: ItemKind,
    ) -> NewEntry {
        NewEntry {
            timestamp: now,
            turn_id: turn_id.map(TurnId::new),
            body: EntryBody::Create {
                item: Item {
                    id: ItemId::new(id),
                    turn_id: None,
                    scope: scope.map(SubagentId::new),
                    session_index,
                    anchor: None,
                    origin: Origin::Live,
                    rewound_by: None,
                    resolution: None,
                    kind,
                },
            },
        }
    }

    #[test]
    fn digest_of_keeps_pre_fresh_session_history_when_rewound_session_has_notice_or_scoped_item() {
        let dir = std::env::temp_dir().join(format!(
            "stead-handoff-digest-{}",
            crate::random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let thread_id = ThreadId::new("t-handoff-digest");
        let thread = Thread {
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
        };

        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                threads::create(tx, &thread, now)?;
                harness_sessions::create_first(tx, &thread_id)?;
                // Session 0: Turn 1 (kept).
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        Some("t1"),
                        "s0-u",
                        0,
                        None,
                        ItemKind::UserMessage {
                            text: "Remember alpha".to_owned(),
                            attachments: Vec::new(),
                            withdrawn: false,
                            sender: None,
                        },
                    ),
                )?;
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        Some("t1"),
                        "s0-a",
                        0,
                        None,
                        ItemKind::AssistantMessage {
                            text: "Noted alpha".to_owned(),
                        },
                    ),
                )?;

                // Session 1: FreshSession + Turn 2.
                harness_sessions::begin(tx, &thread_id, SessionStart::Fresh, now)?;
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(now, None, "s1-fresh", 1, None, ItemKind::FreshSession),
                )?;
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        Some("t2"),
                        "s1-u",
                        1,
                        None,
                        ItemKind::UserMessage {
                            text: "After fresh".to_owned(),
                            attachments: Vec::new(),
                            withdrawn: false,
                            sender: None,
                        },
                    ),
                )?;
                Ok(())
            }
        })
        .unwrap();

        // Before rewind, `FreshSession` on session 1 bounds the digest to session 1.
        let before_rewind = db
            .read(|conn| digest_of(conn, &thread_id))
            .unwrap()
            .unwrap();
        assert!(before_rewind.text.contains("After fresh"));
        assert!(!before_rewind.text.contains("Remember alpha"));

        // Rewind back to session 0: mark session 1's FreshSession and Turn 2 rewound, while a
        // trailing un-rewound Notice and scoped Subagent item arrive on session 1 during shutdown.
        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                for id in ["s1-fresh", "s1-u"] {
                    thread_log::append(
                        tx,
                        &thread_id,
                        NewEntry {
                            timestamp: now,
                            turn_id: None,
                            body: EntryBody::Patch {
                                item_id: ItemId::new(id),
                                patch: Patch::MarkRewound {
                                    rewind_id: RewindId::new("rw-1"),
                                },
                            },
                        },
                    )?;
                }
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        None,
                        "s1-notice",
                        1,
                        None,
                        ItemKind::Notice {
                            level: NoticeLevel::Warning,
                            text: "Process exited".to_owned(),
                        },
                    ),
                )?;
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        Some("t2"),
                        "s1-subagent",
                        1,
                        Some("sub-1"),
                        ItemKind::AssistantMessage {
                            text: "Subagent tail".to_owned(),
                        },
                    ),
                )?;
                Ok(())
            }
        })
        .unwrap();

        let after_rewind = db.read(|conn| digest_of(conn, &thread_id)).unwrap().expect(
            "session 0 history must survive trailing notice/scoped item on rewound session 1",
        );
        assert!(
            after_rewind.text.contains("Remember alpha"),
            "{}",
            after_rewind.text
        );
        assert!(
            after_rewind.text.contains("Noted alpha"),
            "{}",
            after_rewind.text
        );
        assert!(
            !after_rewind.text.contains("After fresh"),
            "{}",
            after_rewind.text
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn digest_of_does_not_leak_history_across_empty_or_in_session_rewound_harness_session() {
        use stead_harness::NativeSessionId;

        let dir = std::env::temp_dir().join(format!(
            "stead-handoff-harness-clear-{}",
            crate::random::uuid().unwrap()
        ));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let now = Timestamp::from_unix_millis(10).unwrap();
        let thread_id = ThreadId::new("t-handoff-clear");
        let thread = Thread {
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
        };

        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                threads::create(tx, &thread, now)?;
                harness_sessions::create_first(tx, &thread_id)?;
                // Session 0: Turn 1 ("Remember secret" -> "Got it").
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        Some("t1"),
                        "s0-u",
                        0,
                        None,
                        ItemKind::UserMessage {
                            text: "Remember secret".to_owned(),
                            attachments: Vec::new(),
                            withdrawn: false,
                            sender: None,
                        },
                    ),
                )?;
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        Some("t1"),
                        "s0-a",
                        0,
                        None,
                        ItemKind::AssistantMessage {
                            text: "Got it".to_owned(),
                        },
                    ),
                )?;
                // Session 1: Harness-initiated switch (`/clear` or `/new-ext`) with no
                // `ItemKind::FreshSession` and no conversation items yet.
                harness_sessions::follow(
                    tx,
                    &thread_id,
                    &NativeSessionId::new("sess-after-clear"),
                    false,
                )?;
                let mapping = harness_sessions::mapping(tx, &thread_id)?.into_next_session();
                harness_sessions::set_mapping(tx, &thread_id, &mapping)?;
                Ok(())
            }
        })
        .unwrap();

        // 1. Untouched empty `SessionStart::Harness` session must block pre-`/clear` history.
        assert_eq!(db.read(|conn| digest_of(conn, &thread_id)).unwrap(), None);

        // 2. Rewinding to an item *within* Session 1 (leaving Session 1 with only an un-rewound
        //    Notice and rewound Turn 2) must still block pre-`/clear` history.
        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        None,
                        "s1-notice",
                        1,
                        None,
                        ItemKind::Notice {
                            level: NoticeLevel::Info,
                            text: "Cleared".to_owned(),
                        },
                    ),
                )?;
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        Some("t2"),
                        "s1-u",
                        1,
                        None,
                        ItemKind::UserMessage {
                            text: "After clear".to_owned(),
                            attachments: Vec::new(),
                            withdrawn: false,
                            sender: None,
                        },
                    ),
                )?;
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        None,
                        "s1-rw-inner",
                        1,
                        None,
                        ItemKind::Rewind {
                            rewind_id: RewindId::new("rw-inner"),
                            target_item_id: ItemId::new("s1-notice"),
                        },
                    ),
                )?;
                thread_log::append(
                    tx,
                    &thread_id,
                    NewEntry {
                        timestamp: now,
                        turn_id: None,
                        body: EntryBody::Patch {
                            item_id: ItemId::new("s1-u"),
                            patch: Patch::MarkRewound {
                                rewind_id: RewindId::new("rw-inner"),
                            },
                        },
                    },
                )?;
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(db.read(|conn| digest_of(conn, &thread_id)).unwrap(), None);

        // 3. Rewinding *past* Session 1 back to Session 0 (`s0-a`) restores Session 0's history.
        db.write({
            let thread_id = thread_id.clone();
            move |tx| {
                thread_log::append(
                    tx,
                    &thread_id,
                    create_entry(
                        now,
                        None,
                        "s1-rw-back",
                        1,
                        None,
                        ItemKind::Rewind {
                            rewind_id: RewindId::new("rw-back"),
                            target_item_id: ItemId::new("s0-a"),
                        },
                    ),
                )?;
                for id in ["s1-notice", "s1-rw-inner"] {
                    thread_log::append(
                        tx,
                        &thread_id,
                        NewEntry {
                            timestamp: now,
                            turn_id: None,
                            body: EntryBody::Patch {
                                item_id: ItemId::new(id),
                                patch: Patch::MarkRewound {
                                    rewind_id: RewindId::new("rw-back"),
                                },
                            },
                        },
                    )?;
                }
                Ok(())
            }
        })
        .unwrap();
        let after_rewind = db
            .read(|conn| digest_of(conn, &thread_id))
            .unwrap()
            .expect("rewinding past a Harness-switched session must keep Session 0 history");
        assert!(after_rewind.text.contains("Remember secret"));
        assert!(after_rewind.text.contains("Got it"));
        assert!(!after_rewind.text.contains("After clear"));

        let _ = fs::remove_dir_all(&dir);
    }
}
