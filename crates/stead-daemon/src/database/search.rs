//! Full-text search over Thread logs via SQLite FTS5 (`trigram remove_diacritics 1`,
//! `contentless_delete=1`).
//!
//! Because the FTS5 table is contentless, `thread_search_items` holds each indexed item's
//! metadata and shares its integer primary key with `thread_search_fts.rowid`. Indexing runs
//! inside the write transaction that records each completed item, deletion removes a Thread's
//! FTS5 rows inside the delete transaction, and snippets are always drawn from `thread_log`.
//!
//! Queries shorter than 3 Unicode scalar values cannot form a trigram, so they fall back to a
//! bounded scan over `thread_search_items` (newest first) using the same case- and
//! diacritic-insensitive substring matching.

use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::Value;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    DEFAULT_SEARCH_LIMIT, MAX_SEARCH_LIMIT, SearchItemKind, ThreadSearchHit,
};
use stead_protocol::thread_log::{
    Entry, EntryBody, Item, ItemId, ItemKind, ItemStatus, Origin, Patch, SubagentId, ThreadId,
};

use super::{WriteTx, thread_log, threads};
use crate::profile::Profiles;

/// Meta key marking that existing `thread_log` entries have been backfilled into search tables.
const BACKFILL_META_KEY: &str = "search_index_version";
const BACKFILL_VERSION: &str = "1";

/// Maximum candidate rows inspected by the `< 3`-character fallback scan.
const SHORT_QUERY_SCAN_CAP: usize = 500;

/// Maximum length of a returned snippet, in Unicode scalar values.
const MAX_SNIPPET_CHARS: usize = 200;

/// Parameters for [`query`].
#[derive(Clone, Debug, Default)]
pub struct SearchQuery<'a> {
    /// Raw query string from the client.
    pub query: &'a str,
    /// Optional Project filter.
    pub project_id: Option<&'a ProjectId>,
    /// Optional Harness id filter (such as `"claude"` or `"pi"`).
    pub harness: Option<&'a str>,
    /// Optional searchable kind filter (empty matches every kind).
    pub kinds: &'a [SearchItemKind],
    /// Optional item origin filter.
    pub origin: Option<Origin>,
    /// Optional result cap (defaults to [`DEFAULT_SEARCH_LIMIT`], clamped to [`MAX_SEARCH_LIMIT`]).
    pub limit: Option<u32>,
}

/// Result of [`query`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchResults {
    /// Matching hits in relevance order (FTS5) or newest-first order (short-query fallback).
    pub hits: Vec<ThreadSearchHit>,
    /// Whether the result or scan cap truncated additional potential matches.
    pub truncated: bool,
}

const SELECT_CANDIDATES: &str =
    "SELECT s.thread_id, t.title, t.project_id, t.archived_at IS NOT NULL,
            s.item_id, s.kind, s.origin, s.scope,
            hs.continuation_key ->> '$.harness', t.profile";

/// Metadata stored in `thread_search_items` alongside each contentless FTS5 row.
struct SearchItemMeta<'a> {
    thread_id: &'a ThreadId,
    item_id: &'a ItemId,
    session_index: u32,
    kind: SearchItemKind,
    origin: Origin,
    scope: Option<&'a SubagentId>,
}

/// Updates the FTS5 index for a single newly appended Thread log entry, inside the same write
/// transaction.
///
/// Only completed searchable content is indexed:
/// - `user_message` text (complete on create),
/// - `assistant_message` text (non-empty on create, or folded when `Patch::SetStatus` reaches a
///   terminal status — covering streamed messages as well as Subagent messages and results),
/// - `plan` text (on create and `Patch::SetPlan`),
/// - `subagent_started` description and prompt (on create and replacement), and
/// - `tool_call` input only (never tool output; indexed when complete).
///
/// Reasoning, tool outputs, and all other item kinds are never indexed.
pub fn index_entry(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    entry: &Entry,
) -> rusqlite::Result<()> {
    match &entry.body {
        EntryBody::Create { item } => index_created_item(tx, thread_id, item),
        EntryBody::Patch {
            item_id,
            patch: Patch::SetPlan { text },
        } => {
            let Some(created) = thread_log::created_item(tx, thread_id, item_id)? else {
                return Ok(());
            };
            if matches!(created.kind, ItemKind::Plan { .. }) {
                upsert(
                    tx,
                    &SearchItemMeta {
                        thread_id,
                        item_id,
                        session_index: created.session_index,
                        kind: SearchItemKind::Plan,
                        origin: created.origin,
                        scope: created.scope.as_ref(),
                    },
                    text,
                )?;
            }
            Ok(())
        }
        EntryBody::Patch {
            item_id,
            patch: Patch::SetStatus { status },
        } if is_terminal_status(*status) => {
            let Some(created) = thread_log::created_item(tx, thread_id, item_id)? else {
                return Ok(());
            };
            match &created.kind {
                ItemKind::ToolCall { input, .. } => {
                    let text = extract_json_text(input);
                    upsert(
                        tx,
                        &SearchItemMeta {
                            thread_id,
                            item_id,
                            session_index: created.session_index,
                            kind: SearchItemKind::ToolCall,
                            origin: created.origin,
                            scope: created.scope.as_ref(),
                        },
                        &text,
                    )
                }
                ItemKind::AssistantMessage { .. } => {
                    let Some(folded) = thread_log::item(tx, thread_id, item_id)? else {
                        return Ok(());
                    };
                    if let ItemKind::AssistantMessage { text } = &folded.kind {
                        upsert(
                            tx,
                            &SearchItemMeta {
                                thread_id,
                                item_id,
                                session_index: folded.session_index,
                                kind: SearchItemKind::AssistantMessage,
                                origin: folded.origin,
                                scope: folded.scope.as_ref(),
                            },
                            text,
                        )?;
                    }
                    Ok(())
                }
                _ => Ok(()),
            }
        }
        EntryBody::Patch { .. } => Ok(()),
    }
}

/// Removes all search metadata and contentless FTS5 rows belonging to `thread_id`.
/// Must run inside the delete transaction before deleting from `threads`.
pub fn delete_thread(tx: &mut WriteTx<'_>, thread_id: &ThreadId) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "DELETE FROM thread_search_fts
         WHERE rowid IN (SELECT id FROM thread_search_items WHERE thread_id = ?1)",
    )?
    .execute([thread_id.as_str()])?;
    tx.prepare_cached("DELETE FROM thread_search_items WHERE thread_id = ?1")?
        .execute([thread_id.as_str()])?;
    Ok(())
}

/// Backfills pre-existing `thread_log` entries once after migrating from a schema without search
/// tables. Idempotent and a single `meta` lookup on subsequent startups.
pub fn backfill(tx: &mut WriteTx<'_>) -> rusqlite::Result<()> {
    let version: Option<String> = tx
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row([BACKFILL_META_KEY], |row| row.get(0))
        .optional()?;
    if version.as_deref() == Some(BACKFILL_VERSION) {
        return Ok(());
    }
    let thread_ids = threads::all_ids(tx)?;
    for thread_id in &thread_ids {
        let Some((_, items)) = thread_log::snapshot(tx, thread_id)? else {
            continue;
        };
        for item in items.as_slice() {
            // In folded snapshots, `AssistantMessage` carries no status field, so any non-empty
            // one is indexed (matching `index_created_item`).
            index_created_item(tx, thread_id, item)?;
        }
    }
    tx.prepare_cached(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
    )?
    .execute(params![BACKFILL_META_KEY, BACKFILL_VERSION])?;
    Ok(())
}

/// Searches indexed Thread log items, returning snippets drawn from `thread_log`.
pub fn query(
    connection: &Connection,
    profiles: &Profiles,
    params: &SearchQuery<'_>,
) -> rusqlite::Result<SearchResults> {
    let limit = params
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .min(MAX_SEARCH_LIMIT) as usize;
    let trimmed = params.query.trim();
    if limit == 0 || trimmed.is_empty() || trimmed.contains('\0') {
        return Ok(SearchResults {
            hits: Vec::new(),
            truncated: false,
        });
    }
    let folded_owned = fold_string(trimmed);
    let folded_query = folded_owned.trim();
    if folded_query.is_empty() {
        return Ok(SearchResults {
            hits: Vec::new(),
            truncated: false,
        });
    }
    if folded_query.chars().count() < 3 {
        query_short_fallback(connection, profiles, params, trimmed, folded_query, limit)
    } else {
        query_fts(connection, profiles, params, trimmed, limit)
    }
}

fn query_fts(
    connection: &Connection,
    profiles: &Profiles,
    params: &SearchQuery<'_>,
    trimmed: &str,
    limit: usize,
) -> rusqlite::Result<SearchResults> {
    let mut sql = format!(
        "{SELECT_CANDIDATES}
         FROM thread_search_fts f
         JOIN thread_search_items s ON s.id = f.rowid
         JOIN threads t ON t.id = s.thread_id
         LEFT JOIN harness_sessions hs
           ON hs.thread_id = s.thread_id AND hs.session_index = s.session_index
         WHERE thread_search_fts MATCH ?"
    );
    let fts_match = fts_phrase_query(trimmed);
    let mut values: Vec<SqlValue> = vec![SqlValue::Text(fts_match)];
    append_filters(&mut sql, &mut values, profiles, params);
    sql.push_str(" ORDER BY bm25(thread_search_fts), s.id DESC LIMIT ?");
    values.push(SqlValue::Integer(
        i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX),
    ));

    let mut statement = connection.prepare(&sql)?;
    let rows: Vec<CandidateRow> = statement
        .query_map(params_from_iter(values), decode_candidate)?
        .collect::<rusqlite::Result<_>>()?;

    let mut hits = Vec::with_capacity(limit.min(rows.len()));
    let mut truncated = false;
    for row in rows {
        if hits.len() == limit {
            truncated = true;
            break;
        }
        let Some((kind, origin, text)) = load_candidate_text(connection, &row)? else {
            continue;
        };
        hits.push(build_hit(row, kind, origin, &text, trimmed, profiles));
    }
    Ok(SearchResults { hits, truncated })
}

fn query_short_fallback(
    connection: &Connection,
    profiles: &Profiles,
    params: &SearchQuery<'_>,
    trimmed: &str,
    folded_query: &str,
    limit: usize,
) -> rusqlite::Result<SearchResults> {
    let mut sql = format!(
        "{SELECT_CANDIDATES}
         FROM thread_search_items s
         JOIN threads t ON t.id = s.thread_id
         LEFT JOIN harness_sessions hs
           ON hs.thread_id = s.thread_id AND hs.session_index = s.session_index
         WHERE 1 = 1"
    );
    let mut values: Vec<SqlValue> = Vec::new();
    append_filters(&mut sql, &mut values, profiles, params);
    sql.push_str(" ORDER BY s.id DESC LIMIT ?");
    values.push(SqlValue::Integer(
        i64::try_from(SHORT_QUERY_SCAN_CAP.saturating_add(1)).unwrap_or(i64::MAX),
    ));

    let mut statement = connection.prepare(&sql)?;
    let rows: Vec<CandidateRow> = statement
        .query_map(params_from_iter(values), decode_candidate)?
        .collect::<rusqlite::Result<_>>()?;

    let mut hits = Vec::with_capacity(limit);
    let mut truncated = false;
    for (scanned, row) in rows.into_iter().enumerate() {
        if scanned >= SHORT_QUERY_SCAN_CAP {
            truncated = true;
            break;
        }
        let Some((kind, origin, text)) = load_candidate_text(connection, &row)? else {
            continue;
        };
        if !fold_string(&text).contains(folded_query) {
            continue;
        }
        if hits.len() == limit {
            truncated = true;
            break;
        }
        hits.push(build_hit(row, kind, origin, &text, trimmed, profiles));
    }
    Ok(SearchResults { hits, truncated })
}

fn load_candidate_text(
    connection: &Connection,
    row: &CandidateRow,
) -> rusqlite::Result<Option<(SearchItemKind, Origin, String)>> {
    let Some(kind) = decode_kind(&row.kind) else {
        return Ok(None);
    };
    let Some(origin) = decode_origin(&row.origin) else {
        return Ok(None);
    };
    let Some(text) = load_item_text(connection, &row.thread_id, &row.item_id, kind)? else {
        return Ok(None);
    };
    Ok(Some((kind, origin, text)))
}

fn build_hit(
    row: CandidateRow,
    kind: SearchItemKind,
    origin: Origin,
    text: &str,
    trimmed_query: &str,
    profiles: &Profiles,
) -> ThreadSearchHit {
    let harness = resolve_harness(row.session_harness, &row.thread_profile, profiles);
    ThreadSearchHit {
        thread_id: row.thread_id,
        thread_title: row.thread_title,
        project_id: row.project_id,
        archived: row.archived,
        item_id: row.item_id,
        scope: row.scope,
        kind,
        origin,
        harness,
        snippet: build_snippet(text, trimmed_query),
    }
}

struct CandidateRow {
    thread_id: ThreadId,
    thread_title: Option<String>,
    project_id: Option<ProjectId>,
    archived: bool,
    item_id: ItemId,
    kind: String,
    origin: String,
    scope: Option<SubagentId>,
    session_harness: Option<String>,
    thread_profile: String,
}

fn decode_candidate(row: &rusqlite::Row<'_>) -> rusqlite::Result<CandidateRow> {
    Ok(CandidateRow {
        thread_id: ThreadId::new(row.get::<_, String>(0)?),
        thread_title: row.get(1)?,
        project_id: row.get::<_, Option<String>>(2)?.map(ProjectId::new),
        archived: row.get(3)?,
        item_id: ItemId::new(row.get::<_, String>(4)?),
        kind: row.get(5)?,
        origin: row.get(6)?,
        scope: row.get::<_, Option<String>>(7)?.map(SubagentId::new),
        session_harness: row.get(8)?,
        thread_profile: row.get(9)?,
    })
}

fn append_filters(
    sql: &mut String,
    values: &mut Vec<SqlValue>,
    profiles: &Profiles,
    params: &SearchQuery<'_>,
) {
    if let Some(project_id) = params.project_id {
        sql.push_str(" AND t.project_id = ?");
        values.push(SqlValue::Text(project_id.as_str().to_owned()));
    }
    if let Some(origin) = params.origin {
        sql.push_str(" AND s.origin = ?");
        values.push(SqlValue::Text(encode_origin(origin).to_owned()));
    }
    if !params.kinds.is_empty() {
        let kinds: Vec<&'static str> = params
            .kinds
            .iter()
            .filter_map(|k| encode_kind(*k))
            .collect();
        if kinds.is_empty() {
            sql.push_str(" AND 0 = 1");
        } else {
            sql.push_str(" AND s.kind IN (");
            for (idx, kind) in kinds.into_iter().enumerate() {
                if idx > 0 {
                    sql.push_str(", ");
                }
                sql.push('?');
                values.push(SqlValue::Text(kind.to_owned()));
            }
            sql.push(')');
        }
    }
    if let Some(harness) = params.harness {
        let matching_profiles: Vec<String> = profiles
            .all()
            .into_iter()
            .filter(|profile| profile.harness.id == harness)
            .map(|profile| profile.slug)
            .collect();
        if matching_profiles.is_empty() {
            sql.push_str(" AND hs.continuation_key ->> '$.harness' = ?");
            values.push(SqlValue::Text(harness.to_owned()));
        } else {
            sql.push_str(
                " AND (hs.continuation_key ->> '$.harness' = ? OR (hs.continuation_key IS NULL AND t.profile IN (",
            );
            values.push(SqlValue::Text(harness.to_owned()));
            for (idx, slug) in matching_profiles.into_iter().enumerate() {
                if idx > 0 {
                    sql.push_str(", ");
                }
                sql.push('?');
                values.push(SqlValue::Text(slug));
            }
            sql.push_str(")))");
        }
    }
}

fn index_created_item(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    item: &Item,
) -> rusqlite::Result<()> {
    let meta = |kind| SearchItemMeta {
        thread_id,
        item_id: &item.id,
        session_index: item.session_index,
        kind,
        origin: item.origin,
        scope: item.scope.as_ref(),
    };
    match &item.kind {
        ItemKind::UserMessage { text, .. } => upsert(tx, &meta(SearchItemKind::UserMessage), text),
        ItemKind::AssistantMessage { text } if !text.is_empty() => {
            upsert(tx, &meta(SearchItemKind::AssistantMessage), text)
        }
        ItemKind::Plan { text } => upsert(tx, &meta(SearchItemKind::Plan), text),
        ItemKind::SubagentStarted {
            description,
            prompt,
            ..
        } => {
            let text = subagent_prompt_text(description, prompt.as_deref());
            upsert(tx, &meta(SearchItemKind::SubagentPrompt), &text)
        }
        ItemKind::ToolCall { input, status, .. } if is_terminal_status(*status) => {
            let text = extract_json_text(input);
            upsert(tx, &meta(SearchItemKind::ToolCall), &text)
        }
        _ => Ok(()),
    }
}

fn upsert(tx: &mut WriteTx<'_>, meta: &SearchItemMeta<'_>, text: &str) -> rusqlite::Result<()> {
    let Some(kind_str) = encode_kind(meta.kind) else {
        return Ok(());
    };
    let origin_str = encode_origin(meta.origin);
    let scope_str = meta.scope.map(SubagentId::as_str);
    let existing: Option<i64> = tx
        .prepare_cached("SELECT id FROM thread_search_items WHERE thread_id = ?1 AND item_id = ?2")?
        .query_row(
            params![meta.thread_id.as_str(), meta.item_id.as_str()],
            |row| row.get(0),
        )
        .optional()?;
    if text.trim().is_empty() {
        if let Some(rowid) = existing {
            tx.prepare_cached("DELETE FROM thread_search_fts WHERE rowid = ?1")?
                .execute([rowid])?;
            tx.prepare_cached("DELETE FROM thread_search_items WHERE id = ?1")?
                .execute([rowid])?;
        }
        return Ok(());
    }
    match existing {
        Some(rowid) => {
            // `contentless_delete=1` forbids UPDATE, so delete then insert under the same rowid.
            tx.prepare_cached("DELETE FROM thread_search_fts WHERE rowid = ?1")?
                .execute([rowid])?;
            tx.prepare_cached(
                "UPDATE thread_search_items
                 SET session_index = ?2, kind = ?3, origin = ?4, scope = ?5
                 WHERE id = ?1",
            )?
            .execute(params![
                rowid,
                meta.session_index,
                kind_str,
                origin_str,
                scope_str
            ])?;
            tx.prepare_cached("INSERT INTO thread_search_fts (rowid, text) VALUES (?1, ?2)")?
                .execute(params![rowid, text])?;
        }
        None => {
            tx.prepare_cached(
                "INSERT INTO thread_search_items
                 (thread_id, item_id, session_index, kind, origin, scope)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?
            .execute(params![
                meta.thread_id.as_str(),
                meta.item_id.as_str(),
                meta.session_index,
                kind_str,
                origin_str,
                scope_str
            ])?;
            let rowid = tx.last_insert_rowid();
            tx.prepare_cached("INSERT INTO thread_search_fts (rowid, text) VALUES (?1, ?2)")?
                .execute(params![rowid, text])?;
        }
    }
    Ok(())
}

/// Loads searchable text directly from `thread_log` (never from FTS5). For `ToolCall`, reads only
/// the creation entry so large streamed outputs are never loaded or parsed.
fn load_item_text(
    connection: &Connection,
    thread_id: &ThreadId,
    item_id: &ItemId,
    kind: SearchItemKind,
) -> rusqlite::Result<Option<String>> {
    let item = match kind {
        SearchItemKind::UserMessage | SearchItemKind::SubagentPrompt | SearchItemKind::ToolCall => {
            thread_log::created_item(connection, thread_id, item_id)?
        }
        SearchItemKind::AssistantMessage | SearchItemKind::Plan => {
            thread_log::item(connection, thread_id, item_id)?
        }
        _ => return Ok(None),
    };
    Ok(item.and_then(|item| searchable_text(&item.kind)))
}

fn searchable_text(kind: &ItemKind) -> Option<String> {
    match kind {
        ItemKind::UserMessage { text, .. }
        | ItemKind::AssistantMessage { text }
        | ItemKind::Plan { text } => Some(text.clone()),
        ItemKind::SubagentStarted {
            description,
            prompt,
            ..
        } => Some(subagent_prompt_text(description, prompt.as_deref())),
        ItemKind::ToolCall { input, .. } => Some(extract_json_text(input)),
        _ => None,
    }
}

fn subagent_prompt_text(description: &str, prompt: Option<&str>) -> String {
    let description = description.trim();
    let prompt = prompt.map(str::trim).filter(|text| !text.is_empty());
    match (description.is_empty(), prompt) {
        (true, None) => String::new(),
        (true, Some(prompt)) => prompt.to_owned(),
        (false, None) => description.to_owned(),
        (false, Some(prompt)) if prompt == description => description.to_owned(),
        (false, Some(prompt)) => format!("{description}\n{prompt}"),
    }
}

/// Flattens a JSON tool-call input into raw unescaped text so substring queries match paths,
/// quotes, and multiline prompts without JSON escape artifacts.
fn extract_json_text(value: &Value) -> String {
    let mut out = String::new();
    append_json_value(value, &mut out);
    out
}

fn append_json_value(value: &Value, out: &mut String) {
    match value {
        Value::Null => {}
        Value::Bool(b) => push_segment(out, if *b { "true" } else { "false" }),
        Value::Number(n) => push_segment(out, &n.to_string()),
        Value::String(text) => {
            if !text.trim().is_empty() {
                push_segment(out, text);
            }
        }
        Value::Array(items) => {
            for item in items {
                append_json_value(item, out);
            }
        }
        Value::Object(map) => {
            for (key, val) in map {
                match val {
                    Value::Null => {}
                    Value::Bool(b) => {
                        push_segment(
                            out,
                            &format!("{key}: {}", if *b { "true" } else { "false" }),
                        );
                    }
                    Value::Number(n) => {
                        push_segment(out, &format!("{key}: {n}"));
                    }
                    Value::String(text) => {
                        if !text.trim().is_empty() {
                            push_segment(out, &format!("{key}: {text}"));
                        }
                    }
                    nested @ (Value::Array(_) | Value::Object(_)) => {
                        let inner = extract_json_text(nested);
                        if !inner.is_empty() {
                            push_segment(out, &format!("{key}: {inner}"));
                        }
                    }
                }
            }
        }
    }
}

fn push_segment(out: &mut String, segment: &str) {
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(segment);
}

fn is_terminal_status(status: ItemStatus) -> bool {
    matches!(
        status,
        ItemStatus::Completed | ItemStatus::Failed | ItemStatus::Stopped
    )
}

fn fts_phrase_query(trimmed: &str) -> String {
    let mut escaped = String::with_capacity(trimmed.len() + 2);
    escaped.push('"');
    for ch in trimmed.chars() {
        if ch == '"' {
            escaped.push('"');
        }
        escaped.push(ch);
    }
    escaped.push('"');
    escaped
}

fn encode_kind(kind: SearchItemKind) -> Option<&'static str> {
    match kind {
        SearchItemKind::UserMessage => Some("user_message"),
        SearchItemKind::AssistantMessage => Some("assistant_message"),
        SearchItemKind::Plan => Some("plan"),
        SearchItemKind::SubagentPrompt => Some("subagent_prompt"),
        SearchItemKind::ToolCall => Some("tool_call"),
        _ => None,
    }
}

fn decode_kind(raw: &str) -> Option<SearchItemKind> {
    match raw {
        "user_message" => Some(SearchItemKind::UserMessage),
        "assistant_message" => Some(SearchItemKind::AssistantMessage),
        "plan" => Some(SearchItemKind::Plan),
        "subagent_prompt" => Some(SearchItemKind::SubagentPrompt),
        "tool_call" => Some(SearchItemKind::ToolCall),
        _ => None,
    }
}

fn encode_origin(origin: Origin) -> &'static str {
    match origin {
        Origin::Live => "live",
        Origin::External => "external",
        Origin::Migrated => "migrated",
    }
}

fn decode_origin(raw: &str) -> Option<Origin> {
    match raw {
        "live" => Some(Origin::Live),
        "external" => Some(Origin::External),
        "migrated" => Some(Origin::Migrated),
        _ => None,
    }
}

fn resolve_harness(
    session_harness: Option<String>,
    thread_profile: &str,
    profiles: &Profiles,
) -> Option<String> {
    session_harness.or_else(|| {
        profiles
            .find(thread_profile)
            .ok()
            .map(|profile| profile.harness.id.to_owned())
    })
}

/// Builds a concise single-line snippet from `text` centered around the first case- and
/// diacritic-insensitive match of `query`.
pub(crate) fn build_snippet(text: &str, query: &str) -> String {
    let collapsed = collapse_whitespace(text);
    let total_chars = collapsed.chars().count();
    if total_chars <= MAX_SNIPPET_CHARS {
        return collapsed;
    }
    let collapsed_query = collapse_whitespace(query);
    let start_char =
        find_folded_char_range(&collapsed, &collapsed_query).map_or(0, |(start, end)| {
            let match_len = end.saturating_sub(start);
            let pad = MAX_SNIPPET_CHARS.saturating_sub(match_len) / 2;
            start
                .saturating_sub(pad)
                .min(total_chars.saturating_sub(MAX_SNIPPET_CHARS))
        });
    let end_char = (start_char + MAX_SNIPPET_CHARS).min(total_chars);
    let slice: String = collapsed
        .chars()
        .skip(start_char)
        .take(end_char - start_char)
        .collect();
    let mut out = String::with_capacity(slice.len() + 6);
    if start_char > 0 {
        out.push('…');
    }
    out.push_str(slice.trim());
    if end_char < total_chars {
        out.push('…');
    }
    out
}

fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(512));
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn find_folded_char_range(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    let (folded_haystack, char_indices) = fold_with_char_indices(haystack);
    let folded_needle = fold_string(needle);
    if folded_needle.is_empty() {
        return None;
    }
    let byte_start = folded_haystack.find(&folded_needle)?;
    let folded_char_start = folded_haystack[..byte_start].chars().count();
    let folded_char_len = folded_needle.chars().count();
    let start = *char_indices.get(folded_char_start)?;
    let end = char_indices
        .get(folded_char_start + folded_char_len)
        .copied()
        .unwrap_or_else(|| haystack.chars().count());
    Some((start, end))
}

fn fold_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if let Some(folded) = fold_char(ch) {
            for lower in folded.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out
}

fn fold_with_char_indices(text: &str) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(text.len());
    let mut indices = Vec::with_capacity(text.len());
    for (idx, ch) in text.chars().enumerate() {
        if let Some(folded) = fold_char(ch) {
            for lower in folded.to_lowercase() {
                out.push(lower);
                indices.push(idx);
            }
        }
    }
    (out, indices)
}

/// Drops combining marks and folds common precomposed Latin diacritics to ASCII base letters,
/// matching SQLite FTS5's `remove_diacritics 1` behaviour for short-query fallback and snippets.
fn fold_char(ch: char) -> Option<char> {
    if ('\u{0300}'..='\u{036f}').contains(&ch) {
        return None;
    }
    let mapped = match ch {
        'À'..='Å' | 'à'..='å' | 'Ā' | 'ā' | 'Ă' | 'ă' | 'Ą' | 'ą' => 'a',
        'Ç' | 'ç' | 'Ć' | 'ć' | 'Č' | 'č' | 'Ĉ' | 'ĉ' | 'Ċ' | 'ċ' => 'c',
        'Ď' | 'ď' | 'Đ' | 'đ' => 'd',
        'È'..='Ë' | 'è'..='ë' | 'Ē' | 'ē' | 'Ĕ' | 'ĕ' | 'Ė' | 'ė' | 'Ę' | 'ę' | 'Ě' | 'ě' => {
            'e'
        }
        'Ğ' | 'ğ' | 'Ĝ' | 'ĝ' | 'Ġ' | 'ġ' | 'Ģ' | 'ģ' => 'g',
        'Ĥ' | 'ĥ' | 'Ħ' | 'ħ' => 'h',
        'Ì'..='Ï' | 'ì'..='ï' | 'Ĩ' | 'ĩ' | 'Ī' | 'ī' | 'Ĭ' | 'ĭ' | 'Į' | 'į' | 'İ' | 'ı' => {
            'i'
        }
        'Ĵ' | 'ĵ' => 'j',
        'Ķ' | 'ķ' => 'k',
        'Ĺ' | 'ĺ' | 'Ļ' | 'ļ' | 'Ľ' | 'ľ' | 'Ł' | 'ł' => 'l',
        'Ñ' | 'ñ' | 'Ń' | 'ń' | 'Ņ' | 'ņ' | 'Ň' | 'ň' => 'n',
        'Ò'..='Ö' | 'Ø' | 'ò'..='ö' | 'ø' | 'Ō' | 'ō' | 'Ŏ' | 'ŏ' | 'Ő' | 'ő' => 'o',
        'Ŕ' | 'ŕ' | 'Ŗ' | 'ŗ' | 'Ř' | 'ř' => 'r',
        'Ś' | 'ś' | 'Ŝ' | 'ŝ' | 'Ş' | 'ş' | 'Š' | 'š' => 's',
        'Ţ' | 'ţ' | 'Ť' | 'ť' | 'Ŧ' | 'ŧ' => 't',
        'Ù'..='Ü'
        | 'ù'..='ü'
        | 'Ũ'
        | 'ũ'
        | 'Ū'
        | 'ū'
        | 'Ŭ'
        | 'ŭ'
        | 'Ů'
        | 'ů'
        | 'Ű'
        | 'ű'
        | 'Ų'
        | 'ų' => 'u',
        'Ŵ' | 'ŵ' => 'w',
        'Ý' | 'Ÿ' | 'ý' | 'ÿ' | 'Ŷ' | 'ŷ' => 'y',
        'Ź' | 'ź' | 'Ż' | 'ż' | 'Ž' | 'ž' => 'z',
        other => other,
    };
    Some(mapped)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use stead_protocol::Timestamp;
    use stead_protocol::thread::{AccessLevel, Thread, ThreadState};
    use stead_protocol::thread_log::EntryBody;

    use super::*;
    use crate::database::{Database, MIGRATIONS, thread_log::NewEntry};
    use crate::random;

    #[test]
    fn delete_thread_removes_fts5_and_metadata_rows() {
        let dir =
            std::env::temp_dir().join(format!("stead-search-del-{}", random::uuid().unwrap()));
        fs::create_dir_all(&dir).unwrap();
        let db = Database::open(
            &dir.join("steady.db"),
            &dir.join("progress"),
            MIGRATIONS,
            Timestamp::from_unix_millis(0).unwrap(),
            |_| (),
        )
        .unwrap();
        let keep_id = ThreadId::new("t-keep");
        let drop_id = ThreadId::new("t-drop");
        let now = Timestamp::from_unix_millis(1).unwrap();
        db.write({
            let keep_id = keep_id.clone();
            let drop_id = drop_id.clone();
            move |tx| {
                for id in [&keep_id, &drop_id] {
                    threads::create(
                        tx,
                        &Thread {
                            id: id.clone(),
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
                }
                thread_log::append(
                    tx,
                    &keep_id,
                    NewEntry {
                        timestamp: now,
                        turn_id: None,
                        body: EntryBody::Create {
                            item: Item {
                                id: ItemId::new("m-keep"),
                                turn_id: None,
                                scope: None,
                                session_index: 0,
                                anchor: None,
                                origin: Origin::Live,
                                rewound_by: None,
                                resolution: None,
                                kind: ItemKind::UserMessage {
                                    text: "unique-shared-needle".to_owned(),
                                    attachments: Vec::new(),
                                    withdrawn: false,
                                    sender: None,
                                },
                            },
                        },
                    },
                )?;
                thread_log::append(
                    tx,
                    &drop_id,
                    NewEntry {
                        timestamp: now,
                        turn_id: None,
                        body: EntryBody::Create {
                            item: Item {
                                id: ItemId::new("m-drop"),
                                turn_id: None,
                                scope: None,
                                session_index: 0,
                                anchor: None,
                                origin: Origin::Live,
                                rewound_by: None,
                                resolution: None,
                                kind: ItemKind::UserMessage {
                                    text: "unique-shared-needle".to_owned(),
                                    attachments: Vec::new(),
                                    withdrawn: false,
                                    sender: None,
                                },
                            },
                        },
                    },
                )?;
                assert!(threads::delete(tx, &drop_id, now)?);
                let meta_count: i64 =
                    tx.query_row("SELECT count(*) FROM thread_search_items", [], |r| r.get(0))?;
                let fts_count: i64 = tx.query_row(
                    "SELECT count(*) FROM thread_search_fts WHERE thread_search_fts MATCH '\"unique-shared-needle\"'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(meta_count, 1);
                assert_eq!(fts_count, 1);
                let remaining_thread: String =
                    tx.query_row("SELECT thread_id FROM thread_search_items", [], |r| {
                        r.get(0)
                    })?;
                assert_eq!(remaining_thread, keep_id.as_str());
                Ok(())
            }
        })
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn snippet_centers_on_diacritic_folded_match_and_escapes_fts_operators() {
        let long = format!(
            "{} CAFÉ au lait {}",
            "prefix ".repeat(30),
            "suffix ".repeat(30)
        );
        let snippet = build_snippet(&long, "cafe");
        assert!(snippet.contains("CAFÉ au lait"), "got: {snippet}");
        assert!(snippet.starts_with('…') && snippet.ends_with('…'));
        assert_eq!(fts_phrase_query("a\"b-c*d"), "\"a\"\"b-c*d\"");

        let multiline = format!(
            "{} alpha\nbeta {} gamma\t\tdelta {}",
            "prefix ".repeat(35),
            "middle ".repeat(35),
            "suffix ".repeat(35)
        );
        let nl_snippet = build_snippet(&multiline, "alpha\nbeta");
        assert!(nl_snippet.contains("alpha beta"), "got: {nl_snippet}");
        assert!(nl_snippet.starts_with('…') && nl_snippet.ends_with('…'));

        let ws_snippet = build_snippet(&multiline, "gamma  delta");
        assert!(ws_snippet.contains("gamma delta"), "got: {ws_snippet}");
        assert!(ws_snippet.starts_with('…') && ws_snippet.ends_with('…'));
    }

    #[test]
    fn extract_json_text_flattens_unescaped_tool_inputs() {
        let value = serde_json::json!({
            "command": "echo \"hi\"\nline2",
            "retries": 3,
            "nested": { "path": "src/main.rs" },
            "empty": "",
            "nothing": null,
        });
        let text = extract_json_text(&value);
        assert!(text.contains("command: echo \"hi\"\nline2"), "{text}");
        assert!(text.contains("retries: 3"), "{text}");
        assert!(text.contains("path: src/main.rs"), "{text}");
        assert!(!text.contains("empty"), "{text}");
        assert!(!text.contains("nothing"), "{text}");
    }
}
