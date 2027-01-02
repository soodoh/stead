//! The Thread logs' tables: each Thread's entries, numbered from 1 with no gaps and never
//! pruned.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, params};
use stead_protocol::Timestamp;
use stead_protocol::thread::ContextUsage;
use stead_protocol::thread_log::{
    Attachment, ContentRef, Entry, EntryBody, Item, ItemId, ItemKind, Items, Patch, ThreadId,
    ToolAttachment, TurnId, fold,
};

use super::{WriteTx, attachments, json, search, threads};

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
    search::index_entry(tx, thread_id, &entry)?;
    attachments::add_to_log(tx, thread_id, &stored_in(&entry.body))?;
    follow_context_usage(tx, thread_id, &entry.body)?;
    tx.changes.logs.insert(thread_id.clone());
    Ok(entry)
}

/// Keeps the Thread's [context usage](threads::context_usage) what its log says, which `body` was
/// just added to. A Subagent's context isn't the Thread's.
fn follow_context_usage(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    body: &EntryBody,
) -> rusqlite::Result<()> {
    match body {
        EntryBody::Create { item } => {
            if let Some(usage) = own_context_usage(item) {
                threads::set_context_usage(tx, thread_id, Some((&item.id, usage)))?;
            }
        }
        EntryBody::Patch {
            item_id,
            patch:
                Patch::SetContextUsage {
                    used_tokens,
                    window_tokens,
                },
        } => {
            if threads::has_context_usage_from(tx, thread_id, item_id)? {
                let usage = ContextUsage {
                    used_tokens: *used_tokens,
                    window_tokens: *window_tokens,
                };
                threads::set_context_usage(tx, thread_id, Some((item_id, usage)))?;
            }
        }
        EntryBody::Patch {
            item_id,
            patch: Patch::MarkRewound { .. },
        } => {
            if threads::has_context_usage_from(tx, thread_id, item_id)? {
                let latest = latest_context_usage(tx, thread_id)?;
                let latest = latest.as_ref().map(|(item_id, usage)| (item_id, *usage));
                threads::set_context_usage(tx, thread_id, latest)?;
            }
        }
        EntryBody::Patch { .. } => {}
    }
    Ok(())
}

/// What `item` says about the context of the Thread's own agent, unless it was rewound.
fn own_context_usage(item: &Item) -> Option<ContextUsage> {
    match item.kind {
        ItemKind::ContextUsage {
            used_tokens,
            window_tokens,
        } if item.scope.is_none() && item.rewound_by.is_none() => Some(ContextUsage {
            used_tokens,
            window_tokens,
        }),
        _ => None,
    }
}

/// The latest context usage in a Thread's log that wasn't rewound, and the item that says so. This
/// reads the whole log.
fn latest_context_usage(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<(ItemId, ContextUsage)>> {
    let mut items = Items::new();
    // The patches of other items do nothing, because those items aren't held.
    let mut statement = connection.prepare_cached(
        "SELECT entry FROM thread_log
         WHERE thread_id = ?1
             AND (entry ->> '$.body.item.type' = 'context_usage'
                 OR entry ->> '$.body.patch.type' IN ('set_context_usage', 'mark_rewound'))
         ORDER BY seq",
    )?;
    for entry in statement.query_map([thread_id.as_str()], decode_entry)? {
        items = fold(items, &entry?);
    }
    let mut newest_first = items.as_slice().iter().rev();
    Ok(newest_first.find_map(|item| Some((item.id.clone(), own_context_usage(item)?))))
}

/// The files that Steady stores and `body` adds to an item.
fn stored_in(body: &EntryBody) -> Vec<&ContentRef> {
    let (sent, returned): (&[Attachment], &[ToolAttachment]) = match body {
        EntryBody::Create { item } => match &item.kind {
            ItemKind::UserMessage { attachments, .. } => (attachments, &[]),
            // A Fork's copy of a call has them from the start.
            ItemKind::ToolCall { attachments, .. } => (&[], attachments),
            _ => (&[], &[]),
        },
        EntryBody::Patch {
            patch: Patch::AddAttachments { attachments },
            ..
        } => (&[], attachments),
        EntryBody::Patch { .. } => (&[], &[]),
    };
    let sent = sent.iter().filter_map(Attachment::stored);
    let returned = returned.iter().filter_map(ToolAttachment::stored);
    sent.chain(returned)
        .map(|stored| &stored.content_ref)
        .collect()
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
    let Some(item) = created_item(tx, thread_id, item_id)? else {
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

/// The item `item_id` of a Thread's log as the last entry that created it has it, without the
/// patches since. The newest items are found first, without reading the rest of the log.
pub fn created_item(
    connection: &Connection,
    thread_id: &ThreadId,
    item_id: &ItemId,
) -> rusqlite::Result<Option<Item>> {
    let created = connection
        .prepare_cached(
            "SELECT entry FROM thread_log
             WHERE thread_id = ?1 AND entry ->> '$.body.item.id' = ?2 ORDER BY seq DESC LIMIT 1",
        )?
        .query_row([thread_id.as_str(), item_id.as_str()], decode_entry)
        .optional()?;
    Ok(match created.map(|entry| entry.body) {
        Some(EntryBody::Create { item }) => Some(item),
        _ => None,
    })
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

/// The seq of the entry that first created the item `item_id` in a Thread's log, if there is one.
pub fn created_seq(
    connection: &Connection,
    thread_id: &ThreadId,
    item_id: &ItemId,
) -> rusqlite::Result<Option<u64>> {
    connection
        .prepare_cached(
            "SELECT min(seq) FROM thread_log
             WHERE thread_id = ?1 AND entry ->> '$.body.item.id' = ?2",
        )?
        .query_row([thread_id.as_str(), item_id.as_str()], |row| {
            row.get::<_, Option<i64>>(0).map(|seq| seq.map(from_sql))
        })
}

/// The ids of items created at or before `max_seq` in a Thread's log.
pub fn created_item_ids_up_to(
    connection: &Connection,
    thread_id: &ThreadId,
    max_seq: u64,
) -> rusqlite::Result<BTreeSet<ItemId>> {
    let mut statement = connection.prepare_cached(
        "SELECT entry ->> '$.body.item.id' FROM thread_log
         WHERE thread_id = ?1 AND seq <= ?2 AND entry ->> '$.body.item.id' IS NOT NULL",
    )?;
    statement
        .query_map(params![thread_id.as_str(), to_sql(max_seq)], |row| {
            Ok(ItemId::new(row.get::<_, String>(0)?))
        })?
        .collect()
}

/// The item `item_id` of a Thread's log as it is now, if there is one.
pub fn item(
    connection: &Connection,
    thread_id: &ThreadId,
    item_id: &ItemId,
) -> rusqlite::Result<Option<Item>> {
    let mut items = Items::new();
    let mut statement = connection.prepare_cached(
        "SELECT entry FROM thread_log
         WHERE thread_id = ?1
             AND ifnull(entry ->> '$.body.item.id', entry ->> '$.body.item_id') = ?2
         ORDER BY seq",
    )?;
    for entry in statement.query_map([thread_id.as_str(), item_id.as_str()], decode_entry)? {
        items = fold(items, &entry?);
    }
    Ok(items.get(item_id).cloned())
}

/// The text of the last message of a Thread's agent that has any, leaving out its Subagents' and
/// what was rewound.
pub fn last_assistant_text(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<String>> {
    let mut newest_first = connection.prepare_cached(
        "SELECT entry ->> '$.body.item.id' FROM thread_log
         WHERE thread_id = ?1
             AND entry ->> '$.body.item.type' = 'assistant_message'
             AND entry ->> '$.body.item.scope' IS NULL
         ORDER BY seq DESC",
    )?;
    for id in newest_first.query_map([thread_id.as_str()], |row| row.get::<_, String>(0))? {
        if let Some(item) = item(connection, thread_id, &ItemId::new(id?))?
            && item.rewound_by.is_none()
            && let ItemKind::AssistantMessage { text } = item.kind
            && !text.trim().is_empty()
        {
            return Ok(Some(text));
        }
    }
    Ok(None)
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

/// The highest `agy_step_index` anchor recorded in `session_index` for each conversation:
/// the unscoped parent session and each scoped child Subagent mapped via `scopes`. An item
/// counts for the session it was last created in, with the anchors that later patches gave it.
pub fn agy_step_cursors(
    connection: &Connection,
    thread_id: &ThreadId,
    session_index: u32,
    scopes: &std::collections::BTreeMap<
        stead_protocol::thread_log::SubagentId,
        stead_harness::NativeSessionId,
    >,
) -> rusqlite::Result<(
    Option<stead_harness::Anchor>,
    std::collections::BTreeMap<stead_harness::NativeSessionId, stead_harness::Anchor>,
)> {
    struct Anchored {
        session_index: u32,
        scope: Option<String>,
        step: Option<u64>,
    }
    // One pass that leaves streamed text in SQLite. Looking up each item's other entries there
    // would read the whole log once per item, because no index covers item ids.
    let mut statement = connection.prepare_cached(
        "SELECT coalesce(entry ->> '$.body.item.id', entry ->> '$.body.item_id'),
                entry ->> '$.body.item.session_index',
                entry ->> '$.body.item.scope',
                coalesce(entry ->> '$.body.item.anchor', entry ->> '$.body.patch.anchor')
         FROM thread_log
         WHERE thread_id = ?1
           AND (entry ->> '$.body.type' = 'create'
                OR entry ->> '$.body.patch.type' = 'set_anchor')
         ORDER BY seq",
    )?;
    let mut items: std::collections::BTreeMap<String, Anchored> = std::collections::BTreeMap::new();
    let mut rows = statement.query([thread_id.as_str()])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let created_in: Option<u32> = row.get(1)?;
        let anchor: Option<String> = row.get(3)?;
        let step = anchor.and_then(|anchor| anchor.parse::<u64>().ok());
        match (created_in, items.get_mut(&id)) {
            (Some(created_in), Some(item)) if item.session_index != created_in => {
                item.session_index = created_in;
                item.step = step;
            }
            (_, Some(item)) => item.step = item.step.max(step),
            (Some(session_index), None) => {
                let scope = row.get(2)?;
                let item = Anchored {
                    session_index,
                    scope,
                    step,
                };
                items.insert(id, item);
            }
            // A patch of an item that was never created.
            (None, None) => {}
        }
    }
    let mut parent = None;
    let mut children = std::collections::BTreeMap::new();
    for item in items.into_values() {
        if item.session_index != session_index {
            continue;
        }
        let Some(step) = item.step else {
            continue;
        };
        match item.scope {
            None => parent = parent.max(Some(step)),
            Some(scope) => {
                let scope = stead_protocol::thread_log::SubagentId::new(scope);
                if let Some(native_id) = scopes.get(&scope) {
                    let highest = children.entry(native_id.clone()).or_insert(step);
                    *highest = step.max(*highest);
                }
            }
        }
    }
    let anchor = |step: u64| stead_harness::Anchor::agy_step_index(step.to_string());
    Ok((
        parent.map(anchor),
        children
            .into_iter()
            .map(|(id, step)| (id, anchor(step)))
            .collect(),
    ))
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
    use std::collections::BTreeMap;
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
                    model_options: BTreeMap::new(),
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
                        withdrawn: false,
                        sender: None,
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
                    model_options: BTreeMap::new(),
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
                        withdrawn: false,
                        sender: None,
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

    #[test]
    fn agy_step_cursors_picks_max_numeric_step_per_conversation_in_session() {
        use std::collections::BTreeMap;

        use stead_harness::{Anchor, NativeSessionId};
        use stead_protocol::thread_log::{HarnessAnchor, SubagentId};

        let dir = std::env::temp_dir().join(format!("stead-agy-cur-{}", random::uuid().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let thread_id = ThreadId::new("t-agy");
        let sub_a = SubagentId::new("sub-a");
        let native_a = NativeSessionId::new("conv-a");
        let scopes = BTreeMap::from([(sub_a.clone(), native_a.clone())]);
        let make =
            |id: &str, session_index: u32, scope: Option<SubagentId>, value: &str| NewEntry {
                timestamp: Timestamp::from_unix_millis(0).unwrap(),
                turn_id: None,
                body: EntryBody::Create {
                    item: Item {
                        id: ItemId::new(id),
                        turn_id: None,
                        scope,
                        session_index,
                        anchor: Some(HarnessAnchor::new(value)),
                        origin: Origin::Live,
                        rewound_by: None,
                        resolution: None,
                        kind: ItemKind::AssistantMessage {
                            text: "hi".to_owned(),
                        },
                    },
                },
            };
        db.write(move |tx| {
            threads::create(
                tx,
                &Thread {
                    id: thread_id.clone(),
                    project_id: None,
                    cwd: "/".to_owned(),
                    title: None,
                    state: ThreadState::Idle,
                    profile: "agy".to_owned(),
                    model: None,
                    effort: None,
                    model_options: BTreeMap::new(),
                    access_level: AccessLevel::FullAccess,
                    plan_mode: false,
                    parent: None,
                },
                Timestamp::from_unix_millis(0).unwrap(),
            )?;
            append(tx, &thread_id, make("p-9", 1, None, "9"))?;
            append(tx, &thread_id, make("p-10", 1, None, "10"))?;
            append(tx, &thread_id, make("p-old", 0, None, "99"))?;
            append(tx, &thread_id, make("p-non-numeric", 1, None, "step-500"))?;
            // Streamed AppendText patches are skipped in SQL.
            append(
                tx,
                &thread_id,
                NewEntry {
                    timestamp: Timestamp::from_unix_millis(0).unwrap(),
                    turn_id: None,
                    body: EntryBody::Patch {
                        item_id: ItemId::new("p-10"),
                        patch: stead_protocol::thread_log::Patch::AppendText {
                            text: " streamed".to_owned(),
                        },
                    },
                },
            )?;
            // `set_anchor` patches on both unscoped parent and scoped child items are included.
            append(
                tx,
                &thread_id,
                NewEntry {
                    timestamp: Timestamp::from_unix_millis(0).unwrap(),
                    turn_id: None,
                    body: EntryBody::Patch {
                        item_id: ItemId::new("p-10"),
                        patch: stead_protocol::thread_log::Patch::SetAnchor {
                            anchor: HarnessAnchor::new("14"),
                        },
                    },
                },
            )?;
            // An item created in session 1 and moved to session 0 must not count for session 1.
            append(tx, &thread_id, make("p-moved-out", 1, None, "50"))?;
            move_to_session(
                tx,
                &thread_id,
                &ItemId::new("p-moved-out"),
                0,
                Timestamp::from_unix_millis(1).unwrap(),
            )?;
            append(tx, &thread_id, make("c-2", 1, Some(sub_a.clone()), "2"))?;
            append(tx, &thread_id, make("c-12", 1, Some(sub_a), "12"))?;
            append(
                tx,
                &thread_id,
                NewEntry {
                    timestamp: Timestamp::from_unix_millis(0).unwrap(),
                    turn_id: None,
                    body: EntryBody::Patch {
                        item_id: ItemId::new("c-12"),
                        patch: stead_protocol::thread_log::Patch::SetAnchor {
                            anchor: HarnessAnchor::new("15"),
                        },
                    },
                },
            )?;
            let (parent, children) = agy_step_cursors(tx, &thread_id, 1, &scopes)?;
            assert_eq!(parent, Some(Anchor::agy_step_index("14")));
            assert_eq!(children.get(&native_a), Some(&Anchor::agy_step_index("15")));
            Ok(())
        })
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
