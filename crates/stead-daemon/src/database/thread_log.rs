//! The Thread logs' tables: each Thread's entries, numbered from 1 with no gaps and never
//! pruned.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, params};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::{Entry, EntryBody, Item, ItemId, Items, ThreadId, TurnId, fold};

use super::{WriteTx, json};

/// An entry that has no seq yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewEntry {
    /// When it was recorded.
    pub timestamp: Timestamp,
    /// The Turn it belongs to, if any.
    pub turn_id: Option<TurnId>,
    /// What it does.
    pub body: EntryBody,
}

/// Adds `entry` at the end of a Thread's log, and returns it with the seq it got. Once `tx`
/// commits, every subscriber to the log is sent it. It fails when there is no such Thread.
pub fn append(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    entry: NewEntry,
) -> rusqlite::Result<Entry> {
    let seq = last_seq(tx, thread_id)?.ok_or(rusqlite::Error::QueryReturnedNoRows)? + 1;
    let entry = Entry {
        seq,
        timestamp: entry.timestamp,
        turn_id: entry.turn_id,
        body: entry.body,
    };
    tx.prepare_cached("INSERT INTO thread_log (thread_id, seq, entry) VALUES (?1, ?2, ?3)")?
        .execute(params![
            thread_id.as_str(),
            to_sql(seq),
            json::encode(&entry)?
        ])?;
    tx.changes.logs.insert(thread_id.clone());
    Ok(entry)
}

/// Has the item `item_id` of a Thread's log, which has no Turn yet, belong to the Harness session
/// `session_index`. The new entry takes the place of the one that created the item, so the item
/// stays where it is.
pub fn move_to_session(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item_id: &ItemId,
    session_index: u32,
    timestamp: Timestamp,
) -> rusqlite::Result<()> {
    let created = tx
        .prepare_cached(
            "SELECT entry FROM thread_log
             WHERE thread_id = ?1 AND entry ->> '$.body.item.id' = ?2 ORDER BY seq DESC LIMIT 1",
        )?
        .query_row([thread_id.as_str(), item_id.as_str()], decode_entry)
        .optional()?;
    let Some(EntryBody::Create { item }) = created.map(|entry| entry.body) else {
        return Ok(());
    };
    if item.session_index != session_index {
        let item = Item {
            session_index,
            ..item
        };
        let entry = NewEntry {
            timestamp,
            turn_id: None,
            body: EntryBody::Create { item },
        };
        append(tx, thread_id, entry)?;
    }
    Ok(())
}

/// The seq of the last entry of a Thread's log, 0 when it's empty, or `None` when there is
/// no such Thread.
pub fn last_seq(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<Option<u64>> {
    connection
        .prepare_cached(
            "SELECT (SELECT ifnull(max(seq), 0) FROM thread_log WHERE thread_id = threads.id)
             FROM threads WHERE id = ?1",
        )?
        .query_row([thread_id.as_str()], |row| row.get(0).map(from_sql))
        .optional()
}

/// Whether a Thread's log already has a Turn in `session_index`, or (when `include_messages` is
/// set) a user message that still belongs to it.
pub fn has_session_activity(
    connection: &Connection,
    thread_id: &ThreadId,
    session_index: u32,
    include_messages: bool,
) -> rusqlite::Result<bool> {
    if include_messages {
        connection
            .prepare_cached(
                "SELECT EXISTS (
                     SELECT 1
                     FROM thread_log AS created
                     WHERE created.thread_id = ?1
                       AND created.entry ->> '$.body.type' = 'create'
                       AND created.entry ->> '$.body.item.session_index' = ?2
                       AND (
                           created.entry ->> '$.body.item.type' IN ('turn_started', 'turn_finished')
                           OR (
                               created.entry ->> '$.body.item.type' = 'user_message'
                               AND NOT EXISTS (
                                   SELECT 1
                                   FROM thread_log AS moved
                                   WHERE moved.thread_id = created.thread_id
                                     AND moved.seq > created.seq
                                     AND moved.entry ->> '$.body.type' = 'create'
                                     AND moved.entry ->> '$.body.item.id' =
                                         created.entry ->> '$.body.item.id'
                               )
                           )
                       )
                 )",
            )?
            .query_row(params![thread_id.as_str(), session_index], |row| row.get(0))
    } else {
        connection
            .prepare_cached(
                "SELECT EXISTS (
                     SELECT 1
                     FROM thread_log
                     WHERE thread_id = ?1
                       AND entry ->> '$.body.type' = 'create'
                       AND entry ->> '$.body.item.session_index' = ?2
                       AND entry ->> '$.body.item.type' IN ('turn_started', 'turn_finished')
                 )",
            )?
            .query_row(params![thread_id.as_str(), session_index], |row| row.get(0))
    }
}

/// All Harness-native anchor values recorded on unscoped items in `session_index` of a Thread's
/// log, both on item creation and via `set_anchor` patches. Used only when a session reader
/// reports [`AnchorNotFound`](stead_harness::ReaderError::AnchorNotFound) after truncation.
pub fn session_anchors(
    connection: &Connection,
    thread_id: &ThreadId,
    session_index: u32,
) -> rusqlite::Result<BTreeSet<String>> {
    let mut statement = connection.prepare_cached(
        "SELECT anchor FROM (
             SELECT created.entry ->> '$.body.item.anchor' AS anchor
             FROM thread_log AS created
             WHERE created.thread_id = ?1
               AND created.entry ->> '$.body.type' = 'create'
               AND created.entry ->> '$.body.item.scope' IS NULL
               AND created.entry ->> '$.body.item.session_index' = ?2
               AND created.entry ->> '$.body.item.anchor' IS NOT NULL
               AND NOT EXISTS (
                   SELECT 1
                   FROM thread_log AS moved
                   WHERE moved.thread_id = created.thread_id
                     AND moved.seq > created.seq
                     AND moved.entry ->> '$.body.type' = 'create'
                     AND moved.entry ->> '$.body.item.id' = created.entry ->> '$.body.item.id'
               )
             UNION
             SELECT tl.entry ->> '$.body.patch.anchor' AS anchor
             FROM thread_log AS tl
             WHERE tl.thread_id = ?1
               AND tl.entry ->> '$.body.type' = 'patch'
               AND tl.entry ->> '$.body.patch.type' = 'set_anchor'
               AND EXISTS (
                   SELECT 1
                   FROM thread_log AS created
                   WHERE created.thread_id = tl.thread_id
                     AND created.entry ->> '$.body.type' = 'create'
                     AND created.entry ->> '$.body.item.id' = tl.entry ->> '$.body.item_id'
                     AND created.entry ->> '$.body.item.scope' IS NULL
                     AND created.entry ->> '$.body.item.session_index' = ?2
                     AND NOT EXISTS (
                         SELECT 1
                         FROM thread_log AS moved
                         WHERE moved.thread_id = created.thread_id
                           AND moved.seq > created.seq
                           AND moved.entry ->> '$.body.type' = 'create'
                           AND moved.entry ->> '$.body.item.id' = created.entry ->> '$.body.item.id'
                     )
               )
         )
         WHERE anchor IS NOT NULL",
    )?;
    statement
        .query_map(params![thread_id.as_str(), session_index], |row| row.get(0))?
        .collect()
}

/// Whether a Thread's log already has at least one `user_message` or `turn_started` item.
/// Used to distinguish empty Draft Threads from started Threads in the Environment index.
pub fn has_conversation(connection: &Connection, thread_id: &ThreadId) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT EXISTS (
                 SELECT 1 FROM thread_log
                 WHERE thread_id = ?1
                   AND entry ->> '$.body.type' = 'create'
                   AND entry ->> '$.body.item.type' IN ('user_message', 'turn_started')
             )",
        )?
        .query_row([thread_id.as_str()], |row| row.get(0))
}

/// Up to `limit` entries of a Thread's log after `seq`, in order.
pub fn entries_after(
    connection: &Connection,
    thread_id: &ThreadId,
    seq: u64,
    limit: usize,
) -> rusqlite::Result<Vec<Entry>> {
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    connection
        .prepare_cached(
            "SELECT entry FROM thread_log WHERE thread_id = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3",
        )?
        .query_map(
            params![thread_id.as_str(), to_sql(seq), limit],
            decode_entry,
        )?
        .collect()
}

/// A Thread's whole log folded into items, and the seq of the last entry in them, or `None`
/// when there is no such Thread.
pub fn snapshot(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<(u64, Items)>> {
    let Some(last_seq) = last_seq(connection, thread_id)? else {
        return Ok(None);
    };
    Ok(Some((last_seq, items_at(connection, thread_id, last_seq)?)))
}

/// A Thread's log up to and including the entry `seq`, folded into items.
pub fn items_at(
    connection: &Connection,
    thread_id: &ThreadId,
    seq: u64,
) -> rusqlite::Result<Items> {
    let mut items = Items::new();
    let mut statement = connection.prepare_cached(
        "SELECT entry FROM thread_log WHERE thread_id = ?1 AND seq <= ?2 ORDER BY seq",
    )?;
    for entry in statement.query_map(params![thread_id.as_str(), to_sql(seq)], decode_entry)? {
        items = fold(items, &entry?);
    }
    Ok(items)
}

fn decode_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    json::get(row, 0)
}

/// SQLite's integers are signed. No log, spool or index reaches a seq past them.
pub(super) fn to_sql(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

pub(super) fn from_sql(seq: i64) -> u64 {
    u64::try_from(seq).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
    use stead_protocol::thread_log::{ItemKind, Origin, ProfileSlug, ProfileSwitch};

    use super::*;
    use crate::database::{Database, MIGRATIONS, threads};
    use crate::random;

    fn item(id: &str, session_index: u32, kind: ItemKind) -> NewEntry {
        NewEntry {
            timestamp: Timestamp::from_unix_millis(0).unwrap(),
            turn_id: None,
            body: EntryBody::Create {
                item: Item {
                    id: ItemId::new(id),
                    turn_id: None,
                    scope: None,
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
    fn has_session_activity_tracks_turns_and_unmoved_messages() {
        let dir = std::env::temp_dir().join(format!("stead-log-{}", random::uuid().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let thread_id = ThreadId::new("t-1");
        let now = Timestamp::from_unix_millis(1).unwrap();
        db.write(move |tx| {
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
                    access_level: AccessLevel::FullAccess,
                    plan_mode: false,
                    parent: None,
                },
                now,
            )?;
            assert!(!has_session_activity(tx, &thread_id, 0, true)?);
            assert!(!has_session_activity(tx, &thread_id, 0, false)?);

            // Session markers alone don't count as activity.
            append(
                tx,
                &thread_id,
                item(
                    "p-1",
                    0,
                    ItemKind::ProfileChanged {
                        from_profile: ProfileSlug::new("pi"),
                        to_profile: ProfileSlug::new("claude"),
                        switch: ProfileSwitch::Native,
                    },
                ),
            )?;
            append(tx, &thread_id, item("f-1", 1, ItemKind::FreshSession))?;
            assert!(!has_session_activity(tx, &thread_id, 0, true)?);
            assert!(!has_session_activity(tx, &thread_id, 1, true)?);

            // A message created for session 1 and then moved back to session 0 no longer counts
            // as activity in session 1.
            append(
                tx,
                &thread_id,
                item(
                    "m-1",
                    1,
                    ItemKind::UserMessage {
                        text: "Hi".to_owned(),
                        attachments: Vec::new(),
                    },
                ),
            )?;
            assert!(has_session_activity(tx, &thread_id, 1, true)?);
            assert!(!has_session_activity(tx, &thread_id, 1, false)?);
            move_to_session(tx, &thread_id, &ItemId::new("m-1"), 0, now)?;
            assert!(!has_session_activity(tx, &thread_id, 1, true)?);
            assert!(has_session_activity(tx, &thread_id, 0, true)?);
            assert!(!has_session_activity(tx, &thread_id, 0, false)?);

            // A Turn counts regardless of `include_messages`.
            append(
                tx,
                &thread_id,
                item(
                    "turn-1",
                    0,
                    ItemKind::TurnStarted {
                        cause: stead_protocol::thread_log::TurnCause::Message,
                    },
                ),
            )?;
            assert!(has_session_activity(tx, &thread_id, 0, false)?);
            assert!(!has_session_activity(tx, &thread_id, 1, true)?);
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_anchors_respects_move_to_session_for_create_and_set_anchor_patches() {
        use stead_protocol::thread_log::{HarnessAnchor, Patch};

        let dir = std::env::temp_dir().join(format!("stead-anchors-{}", random::uuid().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let thread_id = ThreadId::new("t-anchors");
        let now = Timestamp::from_unix_millis(1).unwrap();
        db.write(move |tx| {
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
                    access_level: AccessLevel::FullAccess,
                    plan_mode: false,
                    parent: None,
                },
                now,
            )?;
            // Message created on session 0, moved to session 1, then anchored via `set_anchor`.
            append(
                tx,
                &thread_id,
                item(
                    "m-moved",
                    0,
                    ItemKind::UserMessage {
                        text: "Moved".to_owned(),
                        attachments: Vec::new(),
                    },
                ),
            )?;
            move_to_session(tx, &thread_id, &ItemId::new("m-moved"), 1, now)?;
            append(
                tx,
                &thread_id,
                NewEntry {
                    timestamp: now,
                    turn_id: None,
                    body: EntryBody::Patch {
                        item_id: ItemId::new("m-moved"),
                        patch: Patch::SetAnchor {
                            anchor: HarnessAnchor::new("u-moved"),
                        },
                    },
                },
            )?;
            // Item created with an anchor on session 0 and left on session 0.
            append(
                tx,
                &thread_id,
                NewEntry {
                    timestamp: now,
                    turn_id: None,
                    body: EntryBody::Create {
                        item: Item {
                            id: ItemId::new("a-stay"),
                            turn_id: None,
                            scope: None,
                            session_index: 0,
                            anchor: Some(HarnessAnchor::new("a-0")),
                            origin: Origin::Live,
                            rewound_by: None,
                            resolution: None,
                            kind: ItemKind::AssistantMessage {
                                text: "Kept".to_owned(),
                            },
                        },
                    },
                },
            )?;

            assert_eq!(
                session_anchors(tx, &thread_id, 0)?,
                BTreeSet::from(["a-0".to_owned()])
            );
            assert_eq!(
                session_anchors(tx, &thread_id, 1)?,
                BTreeSet::from(["u-moved".to_owned()])
            );
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
