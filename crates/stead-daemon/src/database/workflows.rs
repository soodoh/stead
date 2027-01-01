//! Workflow persistence in Steady's SQLite database: active Workflow definitions, version source
//! closures, and the [`JournalStore`] implementation over [`WriteTx`].
//!
//! Because [`WriteTx`] implements [`JournalStore`] directly, every journal write commits in the
//! same single-writer SQLite transaction as Thread, outbox, Needs you, and Environment index
//! updates.

use std::collections::BTreeMap;
use std::fmt;

use rusqlite::types::{Type, Value as SqlValue, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde::Deserialize;
use serde::de::IntoDeserializer;
use serde_json::Value;
use stead_engine::{
    CallKind, CallRecord, ClockKey, ClockRead, ClockSource, ConcurrencyPlace, DeletedKeyReceipt,
    JournalStore, LoadedEntry, LoadedFolder, MetadataUpdate, PoolPlace, RegisteredWorkflow, Run,
    RunId, RunState, RunsFilter, StoreEntry, Timer, TimerTarget, VersionHash, VersionSource,
    WorkflowDefinition,
};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::ThreadId;

use super::threads::get_optional_timestamp;
use super::{WriteTx, json};

/// Selects the columns that [`decode_registered_workflow`] reads.
macro_rules! select_definitions {
    ($rest:literal) => {
        concat!(
            "SELECT entry_path, version, definition FROM workflow_definitions ",
            $rest
        )
    };
}

/// Selects the columns that [`decode_run`] reads.
const SELECT_RUNS: &str =
    "SELECT id, workflow, key, version, upgrade_to, payload, title, tags, subject,
        state, end_json, stop_agents, result, error, resumes,
        created_at, started_at, finished_at
 FROM workflow_runs";

/// Selects the columns that [`decode_pool_place`] reads.
macro_rules! select_pool_places {
    ($rest:literal) => {
        concat!(
            "SELECT pool, run_id, call, held FROM workflow_pool_places ",
            $rest
        )
    };
}

/// Replaces the persisted active Workflow entry points and definitions with `folder`, saving each
/// entry point's version source closure into `workflow_versions` first. Historical version sources
/// remain in `workflow_versions` so existing pinned Runs continue to replay after reloads. The
/// Triggers of Workflows that aren't in `folder` stop: their timers go.
pub fn replace_definitions(tx: &mut WriteTx<'_>, folder: &LoadedFolder) -> rusqlite::Result<()> {
    for entry in folder.entries() {
        tx.put_version(&VersionSource {
            version: entry.version.clone(),
            entry_path: entry.path.clone(),
            sources: entry.sources.clone(),
        })?;
    }
    tx.prepare_cached("DELETE FROM workflow_definitions")?
        .execute([])?;
    tx.prepare_cached("DELETE FROM workflow_entries")?
        .execute([])?;
    let mut insert_entry = tx.prepare_cached(
        "INSERT INTO workflow_entries (entry_path, version)
         VALUES (?1, ?2)",
    )?;
    let mut insert_def = tx.prepare_cached(
        "INSERT INTO workflow_definitions (name, entry_path, version, position, definition)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for entry in folder.entries() {
        insert_entry.execute(params![entry.path, entry.version.as_str()])?;
        for (position, definition) in entry.definitions.iter().enumerate() {
            let position = u64_to_sql(position as u64)?;
            insert_def.execute(params![
                definition.name,
                entry.path,
                entry.version.as_str(),
                position,
                json::encode(definition)?,
            ])?;
        }
    }
    tx.prepare_cached(
        "DELETE FROM workflow_timers
         WHERE kind = 'trigger' AND owner NOT IN (SELECT name FROM workflow_definitions)",
    )?
    .execute([])?;
    Ok(())
}

/// Reads every persisted active Workflow definition, ordered by entry path and declaration order.
pub fn definitions(connection: &Connection) -> rusqlite::Result<Vec<RegisteredWorkflow>> {
    connection
        .prepare_cached(select_definitions!("ORDER BY entry_path ASC, position ASC"))?
        .query_map([], decode_registered_workflow)?
        .collect()
}

/// Reads one persisted active Workflow definition by its unique name.
pub fn definition(
    connection: &Connection,
    name: &str,
) -> rusqlite::Result<Option<RegisteredWorkflow>> {
    connection
        .prepare_cached(select_definitions!("WHERE name = ?1"))?
        .query_row([name], decode_registered_workflow)
        .optional()
}

/// Reads the persisted active entry points together with their version source closures and
/// Workflow definitions (including entry points exporting `[]`), ordered by canonical entry path.
pub fn loaded_entries(connection: &Connection) -> rusqlite::Result<Vec<LoadedEntry>> {
    let mut stmt = connection.prepare_cached(
        "SELECT e.entry_path, e.version, v.sources, d.definition
         FROM workflow_entries AS e
         JOIN workflow_versions AS v ON v.version = e.version
         LEFT JOIN workflow_definitions AS d ON d.entry_path = e.entry_path
         ORDER BY e.entry_path ASC, d.position ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut entries: Vec<LoadedEntry> = Vec::new();
    while let Some(row) = rows.next()? {
        let entry_path: String = row.get(0)?;
        let version = decode_version_hash(row, 1)?;
        let definition: Option<WorkflowDefinition> = json::get_optional(row, 3)?;
        if let Some(last) = entries.last_mut()
            && last.path == entry_path
        {
            if let Some(definition) = definition {
                last.definitions.push(definition);
            }
            continue;
        }
        let sources: BTreeMap<String, String> = json::get(row, 2)?;
        entries.push(LoadedEntry {
            path: entry_path,
            version,
            sources,
            definitions: definition.into_iter().collect(),
        });
    }
    Ok(entries)
}

/// Reads a Run by its id.
pub fn run(connection: &Connection, id: &RunId) -> rusqlite::Result<Option<Run>> {
    connection
        .prepare_cached(&format!("{SELECT_RUNS} WHERE id = ?1"))?
        .query_row([id.as_str()], decode_run)
        .optional()
}

/// Finds the Run of `workflow` that holds `key`, whatever its state and version.
pub fn run_by_key(
    connection: &Connection,
    workflow: &str,
    key: &str,
) -> rusqlite::Result<Option<Run>> {
    connection
        .prepare_cached(&format!("{SELECT_RUNS} WHERE workflow = ?1 AND key = ?2"))?
        .query_row([workflow, key], decode_run)
        .optional()
}

/// Lists Runs matching `filter`, ordered newest first by `COALESCE(started_at, created_at) DESC`,
/// then `id DESC`.
pub fn list_runs(connection: &Connection, filter: &RunsFilter) -> rusqlite::Result<Vec<Run>> {
    let cursor = match &filter.before {
        Some(before) => {
            let found = connection
                .prepare_cached(
                    "SELECT coalesce(started_at, created_at), id
                     FROM workflow_runs
                     WHERE id = ?1",
                )?
                .query_row([before.as_str()], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .optional()?;
            let Some(cursor) = found else {
                return Ok(Vec::new());
            };
            Some(cursor)
        }
        None => None,
    };

    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<SqlValue> = Vec::new();

    if let Some(workflow) = &filter.workflow {
        let idx = push_param(&mut params, SqlValue::Text(workflow.clone()));
        clauses.push(format!("workflow = ?{idx}"));
    }
    if let Some(status) = filter.status {
        let idx = push_param(
            &mut params,
            SqlValue::Text(run_state_to_str(status).to_owned()),
        );
        clauses.push(format!("state = ?{idx}"));
    }
    if let Some(prefix) = &filter.key_prefix {
        let idx = push_param(&mut params, SqlValue::Blob(prefix.as_bytes().to_vec()));
        clauses.push(format!(
            "key IS NOT NULL AND substr(CAST(key AS BLOB), 1, length(?{idx})) = ?{idx}"
        ));
    }
    if let Some(tag) = &filter.tag {
        let idx = push_param(&mut params, SqlValue::Text(tag.clone()));
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM json_each(workflow_runs.tags) WHERE json_each.value = ?{idx})"
        ));
    }
    if let Some(subject) = &filter.subject {
        let idx = push_param(&mut params, SqlValue::Text(json::encode(subject)?));
        clauses.push(format!("subject = ?{idx}"));
    }
    if let Some((cursor_ts, cursor_id)) = cursor {
        let ts_idx = push_param(&mut params, SqlValue::Integer(cursor_ts));
        let id_idx = push_param(&mut params, SqlValue::Text(cursor_id));
        clauses.push(format!(
            "(coalesce(started_at, created_at) < ?{ts_idx}
              OR (coalesce(started_at, created_at) = ?{ts_idx} AND id < ?{id_idx}))"
        ));
    }

    let limit_idx = push_param(
        &mut params,
        SqlValue::Integer(i64::try_from(filter.effective_limit()).unwrap_or(i64::MAX)),
    );

    let mut sql = String::from(SELECT_RUNS);
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    sql.push_str(&format!(
        " ORDER BY coalesce(started_at, created_at) DESC, id DESC LIMIT ?{limit_idx}"
    ));

    connection
        .prepare_cached(&sql)?
        .query_map(params_from_iter(params.iter()), decode_run)?
        .collect()
}

/// Reads the receipt left behind when a Run of `workflow` with `key` was deleted.
pub fn deleted_key_receipt(
    connection: &Connection,
    workflow: &str,
    key: &str,
) -> rusqlite::Result<Option<DeletedKeyReceipt>> {
    connection
        .prepare_cached(
            "SELECT workflow, key, run_id, deleted_at
             FROM workflow_deleted_keys
             WHERE workflow = ?1 AND key = ?2",
        )?
        .query_row([workflow, key], |row| {
            Ok(DeletedKeyReceipt {
                workflow: row.get(0)?,
                key: row.get(1)?,
                run_id: RunId::new(row.get::<_, String>(2)?),
                deleted_at: row.get(3)?,
            })
        })
        .optional()
}

/// Reads a version's source closure by its hash.
pub fn version(
    connection: &Connection,
    version: &VersionHash,
) -> rusqlite::Result<Option<VersionSource>> {
    connection
        .prepare_cached(
            "SELECT version, entry_path, sources
             FROM workflow_versions
             WHERE version = ?1",
        )?
        .query_row([version.as_str()], |row| {
            Ok(VersionSource {
                version: decode_version_hash(row, 0)?,
                entry_path: row.get(1)?,
                sources: json::get(row, 2)?,
            })
        })
        .optional()
}

/// Reads every durable call of a Run.
pub fn calls(connection: &Connection, run: &RunId) -> rusqlite::Result<Vec<CallRecord>> {
    connection
        .prepare_cached(
            "SELECT name, kind, on_end, started_at, due_at, entered_order, retrying, settled, console
             FROM workflow_calls
             WHERE run_id = ?1",
        )?
        .query_map([run.as_str()], decode_call)?
        .collect()
}

/// Reads every journaled clock and random value of a Run.
pub fn clock_reads(connection: &Connection, run: &RunId) -> rusqlite::Result<Vec<ClockRead>> {
    connection
        .prepare_cached(
            "SELECT source, on_end, has_after, after, ordinal, value
             FROM workflow_clock_reads
             WHERE run_id = ?1",
        )?
        .query_map([run.as_str()], decode_clock_read)?
        .collect()
}

/// Reads every metadata update of a Run, ordered by `sequence` ascending.
pub fn metadata_updates(
    connection: &Connection,
    run: &RunId,
) -> rusqlite::Result<Vec<MetadataUpdate>> {
    connection
        .prepare_cached(
            "SELECT sequence, at, on_end, step, after, ordinal, change
             FROM workflow_metadata_updates
             WHERE run_id = ?1
             ORDER BY sequence ASC",
        )?
        .query_map([run.as_str()], decode_metadata_update)?
        .collect()
}

/// Reads the places in a Pool, held and waited for, in FIFO arrival order.
pub fn pool_places(connection: &Connection, pool: &str) -> rusqlite::Result<Vec<PoolPlace>> {
    connection
        .prepare_cached(select_pool_places!("WHERE pool = ?1 ORDER BY position ASC"))?
        .query_map([pool], decode_pool_place)?
        .collect()
}

/// Reads every Pool place a Run holds or waits for, across all Pools.
pub fn run_pool_places(connection: &Connection, run: &RunId) -> rusqlite::Result<Vec<PoolPlace>> {
    connection
        .prepare_cached(select_pool_places!(
            "WHERE run_id = ?1 ORDER BY pool ASC, position ASC"
        ))?
        .query_map([run.as_str()], decode_pool_place)?
        .collect()
}

/// Reads the places for a Workflow's `concurrency` cap, held and waited for, in FIFO arrival order.
pub fn concurrency_places(
    connection: &Connection,
    workflow: &str,
) -> rusqlite::Result<Vec<ConcurrencyPlace>> {
    connection
        .prepare_cached(
            "SELECT workflow, run_id, held
             FROM workflow_concurrency_places
             WHERE workflow = ?1
             ORDER BY position ASC",
        )?
        .query_map([workflow], decode_concurrency_place)?
        .collect()
}

/// Reads a live Store entry by key.
pub fn store_entry(connection: &Connection, key: &str) -> rusqlite::Result<Option<StoreEntry>> {
    connection
        .prepare_cached(
            "SELECT key, value, revision, writer, updated_at
             FROM workflow_store
             WHERE key = ?1 AND value IS NOT NULL",
        )?
        .query_row([key], decode_store_entry)
        .optional()
}

/// Reads all live Store entries whose key starts with the literal `prefix`, ordered by key.
pub fn store_entries(connection: &Connection, prefix: &str) -> rusqlite::Result<Vec<StoreEntry>> {
    connection
        .prepare_cached(
            "SELECT key, value, revision, writer, updated_at
             FROM workflow_store
             WHERE value IS NOT NULL
               AND substr(CAST(key AS BLOB), 1, length(?1)) = ?1
             ORDER BY key ASC",
        )?
        .query_map([prefix.as_bytes()], decode_store_entry)?
        .collect()
}

/// Reads the highest revision ever written for `key` (including deleted entries), or `0` if never
/// written.
pub fn store_revision(connection: &Connection, key: &str) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("SELECT high_revision FROM workflow_store WHERE key = ?1")?
        .query_row([key], |row| get_u64(row, 0))
        .optional()
        .map(|rev| rev.unwrap_or(0))
}

/// Reads all timers due at or before `now`, earliest first.
pub fn due_timers(connection: &Connection, now: i64) -> rusqlite::Result<Vec<Timer>> {
    connection
        .prepare_cached(
            "SELECT kind, owner, subkey, due_at
             FROM workflow_timers
             WHERE due_at <= ?1
             ORDER BY due_at ASC, kind ASC, owner ASC, subkey ASC",
        )?
        .query_map([now], decode_timer)?
        .collect()
}

/// Output slot for a Workflow agent step currently waiting on a Thread's `submit_output` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingAgentOutput {
    /// Thread running the waiting agent step.
    pub thread_id: ThreadId,
    /// Run waiting on this step.
    pub run_id: RunId,
    /// Step name within `run_id`.
    pub step: String,
    /// JSON Schema that `submit_output({value})` validates against.
    pub output_schema: Value,
    /// Last accepted JSON value (`Some(Value::Null)` is a valid `null` submission), or `None`
    /// before any valid submission.
    pub submitted_value: Option<Value>,
    /// When `submitted_value` was accepted, if any.
    pub submitted_at: Option<Timestamp>,
}

/// Sets or replaces the waiting agent output slot for `thread_id`, clearing any prior submission.
pub fn set_waiting_agent_output(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    run_id: &RunId,
    step: &str,
    output_schema: &Value,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO workflow_agent_outputs (
             thread_id, run_id, step, output_schema, submitted_value, submitted_at
         ) VALUES (?1, ?2, ?3, ?4, NULL, NULL)
         ON CONFLICT (thread_id) DO UPDATE SET
             run_id = excluded.run_id,
             step = excluded.step,
             output_schema = excluded.output_schema,
             submitted_value = NULL,
             submitted_at = NULL",
    )?
    .execute(params![
        thread_id.as_str(),
        run_id.as_str(),
        step,
        json::encode(output_schema)?,
    ])?;
    Ok(())
}

/// Reads the waiting agent output slot for `thread_id`, if any step awaits output on it.
pub fn waiting_agent_output(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Option<WaitingAgentOutput>> {
    connection
        .prepare_cached(
            "SELECT thread_id, run_id, step, output_schema, submitted_value, submitted_at
             FROM workflow_agent_outputs
             WHERE thread_id = ?1",
        )?
        .query_row([thread_id.as_str()], decode_waiting_agent_output)
        .optional()
}

/// Records an accepted `submit_output` value on `thread_id`'s waiting agent step, returning `true`
/// when a waiting slot existed and was updated.
pub fn record_agent_output(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
    value: &Value,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let changed = tx
        .prepare_cached(
            "UPDATE workflow_agent_outputs
             SET submitted_value = ?2, submitted_at = ?3
             WHERE thread_id = ?1",
        )?
        .execute(params![
            thread_id.as_str(),
            json::encode(value)?,
            now.unix_millis(),
        ])?;
    Ok(changed > 0)
}

/// Removes the waiting agent output slot for `thread_id`, if any.
pub fn clear_waiting_agent_output(
    tx: &mut WriteTx<'_>,
    thread_id: &ThreadId,
) -> rusqlite::Result<()> {
    tx.prepare_cached("DELETE FROM workflow_agent_outputs WHERE thread_id = ?1")?
        .execute([thread_id.as_str()])?;
    Ok(())
}

impl JournalStore for WriteTx<'_> {
    type Error = rusqlite::Error;

    fn run(&mut self, id: &RunId) -> Result<Option<Run>, Self::Error> {
        run(self, id)
    }

    fn run_by_key(&mut self, workflow: &str, key: &str) -> Result<Option<Run>, Self::Error> {
        run_by_key(self, workflow, key)
    }

    fn list_runs(&mut self, filter: &RunsFilter) -> Result<Vec<Run>, Self::Error> {
        list_runs(self, filter)
    }

    fn put_run(&mut self, run: &Run) -> Result<(), Self::Error> {
        self.prepare_cached(
            "INSERT INTO workflow_runs (
                 id, workflow, key, version, upgrade_to, payload, title, tags, subject,
                 state, end_json, stop_agents, result, error, resumes,
                 created_at, started_at, finished_at
             ) VALUES (
                 ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                 ?10, ?11, ?12, ?13, ?14, ?15,
                 ?16, ?17, ?18
             )
             ON CONFLICT (id) DO UPDATE SET
                 workflow = excluded.workflow,
                 key = excluded.key,
                 version = excluded.version,
                 upgrade_to = excluded.upgrade_to,
                 payload = excluded.payload,
                 title = excluded.title,
                 tags = excluded.tags,
                 subject = excluded.subject,
                 state = excluded.state,
                 end_json = excluded.end_json,
                 stop_agents = excluded.stop_agents,
                 result = excluded.result,
                 error = excluded.error,
                 resumes = excluded.resumes,
                 created_at = excluded.created_at,
                 started_at = excluded.started_at,
                 finished_at = excluded.finished_at",
        )?
        .execute(params![
            run.id.as_str(),
            run.workflow,
            run.key,
            run.version.as_str(),
            run.upgrade_to.as_ref().map(VersionHash::as_str),
            json::encode(&run.payload)?,
            run.title,
            json::encode(&run.tags)?,
            json::encode_optional(run.subject.as_ref())?,
            run_state_to_str(run.state),
            json::encode_optional(run.end.as_ref())?,
            run.stop_agents,
            json::encode_optional(run.result.as_ref())?,
            json::encode_optional(run.error.as_ref())?,
            run.resumes,
            run.created_at,
            run.started_at,
            run.finished_at,
        ])?;
        Ok(())
    }

    fn remove_run(&mut self, id: &RunId) -> Result<(), Self::Error> {
        let run_id = id.as_str();
        self.prepare_cached("DELETE FROM workflow_calls WHERE run_id = ?1")?
            .execute([run_id])?;
        self.prepare_cached("DELETE FROM workflow_clock_reads WHERE run_id = ?1")?
            .execute([run_id])?;
        self.prepare_cached("DELETE FROM workflow_metadata_updates WHERE run_id = ?1")?
            .execute([run_id])?;
        self.prepare_cached("DELETE FROM workflow_pool_places WHERE run_id = ?1")?
            .execute([run_id])?;
        self.prepare_cached("DELETE FROM workflow_concurrency_places WHERE run_id = ?1")?
            .execute([run_id])?;
        self.prepare_cached(
            "DELETE FROM workflow_timers WHERE kind IN ('call', 'resume') AND owner = ?1",
        )?
        .execute([run_id])?;
        self.prepare_cached("DELETE FROM workflow_agent_outputs WHERE run_id = ?1")?
            .execute([run_id])?;
        self.prepare_cached("DELETE FROM workflow_runs WHERE id = ?1")?
            .execute([run_id])?;
        Ok(())
    }

    fn deleted_key_receipt(
        &mut self,
        workflow: &str,
        key: &str,
    ) -> Result<Option<DeletedKeyReceipt>, Self::Error> {
        deleted_key_receipt(self, workflow, key)
    }

    fn put_deleted_key_receipt(&mut self, receipt: &DeletedKeyReceipt) -> Result<(), Self::Error> {
        self.prepare_cached(
            "INSERT INTO workflow_deleted_keys (workflow, key, run_id, deleted_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (workflow, key) DO UPDATE SET
                 run_id = excluded.run_id,
                 deleted_at = excluded.deleted_at",
        )?
        .execute(params![
            receipt.workflow,
            receipt.key,
            receipt.run_id.as_str(),
            receipt.deleted_at,
        ])?;
        Ok(())
    }

    fn version(&mut self, hash: &VersionHash) -> Result<Option<VersionSource>, Self::Error> {
        version(self, hash)
    }

    fn put_version(&mut self, source: &VersionSource) -> Result<(), Self::Error> {
        self.prepare_cached(
            "INSERT INTO workflow_versions (version, entry_path, sources)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (version) DO UPDATE SET
                 entry_path = excluded.entry_path,
                 sources = excluded.sources",
        )?
        .execute(params![
            source.version.as_str(),
            source.entry_path,
            json::encode(&source.sources)?,
        ])?;
        Ok(())
    }

    fn calls(&mut self, run: &RunId) -> Result<Vec<CallRecord>, Self::Error> {
        calls(self, run)
    }

    fn put_call(&mut self, run: &RunId, call: &CallRecord) -> Result<(), Self::Error> {
        let entered_order = call.entered_order.map(u64_to_sql).transpose()?;
        self.prepare_cached(
            "INSERT INTO workflow_calls (
                 run_id, name, kind, on_end, started_at, due_at, entered_order,
                 retrying, settled, console
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT (run_id, name) DO UPDATE SET
                 kind = excluded.kind,
                 on_end = excluded.on_end,
                 started_at = excluded.started_at,
                 due_at = excluded.due_at,
                 entered_order = excluded.entered_order,
                 retrying = excluded.retrying,
                 settled = excluded.settled,
                 console = excluded.console",
        )?
        .execute(params![
            run.as_str(),
            call.name,
            call_kind_to_str(call.kind),
            call.on_end,
            call.started_at,
            call.due_at,
            entered_order,
            json::encode_optional(call.retrying.as_ref())?,
            json::encode_optional(call.settled.as_ref())?,
            json::encode(&call.console)?,
        ])?;
        Ok(())
    }

    fn clock_reads(&mut self, run: &RunId) -> Result<Vec<ClockRead>, Self::Error> {
        clock_reads(self, run)
    }

    fn put_clock_read(&mut self, run: &RunId, read: &ClockRead) -> Result<(), Self::Error> {
        let (has_after, after) = match &read.key.after {
            Some(name) => (true, name.as_str()),
            None => (false, ""),
        };
        self.prepare_cached(
            "INSERT INTO workflow_clock_reads (
                 run_id, source, on_end, has_after, after, ordinal, value
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (run_id, source, on_end, has_after, after, ordinal) DO UPDATE SET
                 value = excluded.value",
        )?
        .execute(params![
            run.as_str(),
            clock_source_to_str(read.key.source),
            read.key.on_end,
            has_after,
            after,
            read.key.ordinal,
            read.value,
        ])?;
        Ok(())
    }

    fn remove_clock_reads(&mut self, run: &RunId, after: &str) -> Result<(), Self::Error> {
        self.prepare_cached(
            "DELETE FROM workflow_clock_reads
             WHERE run_id = ?1 AND has_after = 1 AND after = ?2",
        )?
        .execute(params![run.as_str(), after])?;
        Ok(())
    }

    fn metadata_updates(&mut self, run: &RunId) -> Result<Vec<MetadataUpdate>, Self::Error> {
        metadata_updates(self, run)
    }

    fn put_metadata_update(
        &mut self,
        run: &RunId,
        update: &MetadataUpdate,
    ) -> Result<(), Self::Error> {
        self.prepare_cached(
            "INSERT INTO workflow_metadata_updates (
                 run_id, sequence, at, on_end, step, after, ordinal, change
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (run_id, sequence) DO UPDATE SET
                 at = excluded.at,
                 on_end = excluded.on_end,
                 step = excluded.step,
                 after = excluded.after,
                 ordinal = excluded.ordinal,
                 change = excluded.change",
        )?
        .execute(params![
            run.as_str(),
            u64_to_sql(update.sequence)?,
            update.at,
            update.on_end,
            update.step,
            update.after,
            update.ordinal,
            json::encode(&update.change)?,
        ])?;
        Ok(())
    }

    fn pool_places(&mut self, pool: &str) -> Result<Vec<PoolPlace>, Self::Error> {
        pool_places(self, pool)
    }

    fn run_pool_places(&mut self, run: &RunId) -> Result<Vec<PoolPlace>, Self::Error> {
        run_pool_places(self, run)
    }

    fn put_pool_place(&mut self, place: &PoolPlace) -> Result<(), Self::Error> {
        self.prepare_cached(
            "INSERT INTO workflow_pool_places (pool, run_id, call, held)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (pool, run_id, call) DO UPDATE SET
                 held = excluded.held",
        )?
        .execute(params![
            place.pool,
            place.run.as_str(),
            place.call,
            place.held,
        ])?;
        Ok(())
    }

    fn remove_pool_place(
        &mut self,
        pool: &str,
        run: &RunId,
        call: &str,
    ) -> Result<(), Self::Error> {
        self.prepare_cached(
            "DELETE FROM workflow_pool_places
             WHERE pool = ?1 AND run_id = ?2 AND call = ?3",
        )?
        .execute(params![pool, run.as_str(), call])?;
        Ok(())
    }

    fn concurrency_places(&mut self, workflow: &str) -> Result<Vec<ConcurrencyPlace>, Self::Error> {
        concurrency_places(self, workflow)
    }

    fn put_concurrency_place(&mut self, place: &ConcurrencyPlace) -> Result<(), Self::Error> {
        self.prepare_cached(
            "INSERT INTO workflow_concurrency_places (workflow, run_id, held)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (workflow, run_id) DO UPDATE SET
                 held = excluded.held",
        )?
        .execute(params![place.workflow, place.run.as_str(), place.held])?;
        Ok(())
    }

    fn remove_concurrency_place(&mut self, workflow: &str, run: &RunId) -> Result<(), Self::Error> {
        self.prepare_cached(
            "DELETE FROM workflow_concurrency_places
             WHERE workflow = ?1 AND run_id = ?2",
        )?
        .execute(params![workflow, run.as_str()])?;
        Ok(())
    }

    fn store_entry(&mut self, key: &str) -> Result<Option<StoreEntry>, Self::Error> {
        store_entry(self, key)
    }

    fn store_entries(&mut self, prefix: &str) -> Result<Vec<StoreEntry>, Self::Error> {
        store_entries(self, prefix)
    }

    fn store_revision(&mut self, key: &str) -> Result<u64, Self::Error> {
        store_revision(self, key)
    }

    fn put_store_entry(&mut self, entry: &StoreEntry) -> Result<(), Self::Error> {
        let revision = u64_to_sql(entry.revision)?;
        self.prepare_cached(
            "INSERT INTO workflow_store (key, value, revision, high_revision, writer, updated_at)
             VALUES (?1, ?2, ?3, ?3, ?4, ?5)
             ON CONFLICT (key) DO UPDATE SET
                 value = excluded.value,
                 revision = excluded.revision,
                 high_revision = max(workflow_store.high_revision, excluded.revision),
                 writer = excluded.writer,
                 updated_at = excluded.updated_at",
        )?
        .execute(params![
            entry.key,
            json::encode(&entry.value)?,
            revision,
            entry.writer.as_ref().map(RunId::as_str),
            entry.updated_at,
        ])?;
        Ok(())
    }

    fn remove_store_entry(&mut self, key: &str) -> Result<(), Self::Error> {
        self.prepare_cached(
            "UPDATE workflow_store
             SET value = NULL, writer = NULL
             WHERE key = ?1",
        )?
        .execute([key])?;
        Ok(())
    }

    fn due_timers(&mut self, now: i64) -> Result<Vec<Timer>, Self::Error> {
        due_timers(self, now)
    }

    fn put_timer(&mut self, timer: &Timer) -> Result<(), Self::Error> {
        let (kind, owner, subkey) = timer_target_parts(&timer.target);
        self.prepare_cached(
            "INSERT INTO workflow_timers (kind, owner, subkey, due_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (kind, owner, subkey) DO UPDATE SET
                 due_at = excluded.due_at",
        )?
        .execute(params![kind, owner, subkey, timer.due_at])?;
        Ok(())
    }

    fn remove_timer(&mut self, target: &TimerTarget) -> Result<(), Self::Error> {
        let (kind, owner, subkey) = timer_target_parts(target);
        self.prepare_cached(
            "DELETE FROM workflow_timers
             WHERE kind = ?1 AND owner = ?2 AND subkey = ?3",
        )?
        .execute(params![kind, owner, subkey])?;
        Ok(())
    }
}

fn push_param(params: &mut Vec<SqlValue>, value: SqlValue) -> usize {
    params.push(value);
    params.len()
}

#[derive(Debug)]
struct InvalidColumnValue(String);

impl fmt::Display for InvalidColumnValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for InvalidColumnValue {}

fn invalid_text(column: usize, detail: impl Into<String>) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        Type::Text,
        Box::new(InvalidColumnValue(detail.into())),
    )
}

fn u64_to_sql(value: u64) -> rusqlite::Result<i64> {
    i64::try_from(value).map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

fn get_u64(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let raw: i64 = row.get(column)?;
    u64::try_from(raw).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, raw))
}

fn get_optional_u64(row: &Row<'_>, column: usize) -> rusqlite::Result<Option<u64>> {
    if row.get_ref(column)? == ValueRef::Null {
        return Ok(None);
    }
    get_u64(row, column).map(Some)
}

fn decode_version_hash(row: &Row<'_>, column: usize) -> rusqlite::Result<VersionHash> {
    let text: String = row.get(column)?;
    let de: serde::de::value::StringDeserializer<serde::de::value::Error> =
        text.into_deserializer();
    VersionHash::deserialize(de).map_err(|error| invalid_text(column, error.to_string()))
}

fn decode_optional_version_hash(
    row: &Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<VersionHash>> {
    if row.get_ref(column)? == ValueRef::Null {
        return Ok(None);
    }
    decode_version_hash(row, column).map(Some)
}

fn run_state_to_str(state: RunState) -> &'static str {
    match state {
        RunState::Running => "running",
        RunState::Waiting => "waiting",
        RunState::Paused => "paused",
        RunState::Held => "held",
        RunState::Suspended => "suspended",
        RunState::Completed => "completed",
        RunState::Stopped => "stopped",
        RunState::Skipped => "skipped",
        RunState::Cancelled => "cancelled",
    }
}

fn decode_run_state(row: &Row<'_>, column: usize) -> rusqlite::Result<RunState> {
    match row.get_ref(column)?.as_str()? {
        "running" => Ok(RunState::Running),
        "waiting" => Ok(RunState::Waiting),
        "paused" => Ok(RunState::Paused),
        "held" => Ok(RunState::Held),
        "suspended" => Ok(RunState::Suspended),
        "completed" => Ok(RunState::Completed),
        "stopped" => Ok(RunState::Stopped),
        "skipped" => Ok(RunState::Skipped),
        "cancelled" => Ok(RunState::Cancelled),
        other => Err(invalid_text(column, format!("unknown run state `{other}`"))),
    }
}

fn call_kind_to_str(kind: CallKind) -> &'static str {
    match kind {
        CallKind::Step => "step",
        CallKind::StepTry => "step_try",
        CallKind::Sleep => "sleep",
        CallKind::Pool => "pool",
    }
}

fn decode_call_kind(row: &Row<'_>, column: usize) -> rusqlite::Result<CallKind> {
    match row.get_ref(column)?.as_str()? {
        "step" => Ok(CallKind::Step),
        "step_try" => Ok(CallKind::StepTry),
        "sleep" => Ok(CallKind::Sleep),
        "pool" => Ok(CallKind::Pool),
        other => Err(invalid_text(column, format!("unknown call kind `{other}`"))),
    }
}

fn clock_source_to_str(source: ClockSource) -> &'static str {
    match source {
        ClockSource::Now => "now",
        ClockSource::Random => "random",
    }
}

fn decode_clock_source(row: &Row<'_>, column: usize) -> rusqlite::Result<ClockSource> {
    match row.get_ref(column)?.as_str()? {
        "now" => Ok(ClockSource::Now),
        "random" => Ok(ClockSource::Random),
        other => Err(invalid_text(
            column,
            format!("unknown clock source `{other}`"),
        )),
    }
}

fn timer_target_parts(target: &TimerTarget) -> (&'static str, &str, &str) {
    match target {
        TimerTarget::Call { run, call } => ("call", run.as_str(), call.as_str()),
        TimerTarget::Resume { run } => ("resume", run.as_str(), ""),
        TimerTarget::Trigger { workflow, trigger } => {
            ("trigger", workflow.as_str(), trigger.as_str())
        }
    }
}

fn decode_registered_workflow(row: &Row<'_>) -> rusqlite::Result<RegisteredWorkflow> {
    Ok(RegisteredWorkflow {
        entry_path: row.get(0)?,
        version: decode_version_hash(row, 1)?,
        definition: json::get(row, 2)?,
    })
}

fn decode_run(row: &Row<'_>) -> rusqlite::Result<Run> {
    Ok(Run {
        id: RunId::new(row.get::<_, String>(0)?),
        workflow: row.get(1)?,
        key: row.get(2)?,
        version: decode_version_hash(row, 3)?,
        upgrade_to: decode_optional_version_hash(row, 4)?,
        payload: json::get(row, 5)?,
        title: row.get(6)?,
        tags: json::get(row, 7)?,
        subject: json::get_optional(row, 8)?,
        state: decode_run_state(row, 9)?,
        end: json::get_optional(row, 10)?,
        stop_agents: row.get(11)?,
        result: json::get_optional(row, 12)?,
        error: json::get_optional(row, 13)?,
        resumes: row.get(14)?,
        created_at: row.get(15)?,
        started_at: row.get(16)?,
        finished_at: row.get(17)?,
    })
}

fn decode_call(row: &Row<'_>) -> rusqlite::Result<CallRecord> {
    Ok(CallRecord {
        name: row.get(0)?,
        kind: decode_call_kind(row, 1)?,
        on_end: row.get(2)?,
        started_at: row.get(3)?,
        due_at: row.get(4)?,
        entered_order: get_optional_u64(row, 5)?,
        retrying: json::get_optional(row, 6)?,
        settled: json::get_optional(row, 7)?,
        console: json::get(row, 8)?,
    })
}

fn decode_clock_read(row: &Row<'_>) -> rusqlite::Result<ClockRead> {
    let source = decode_clock_source(row, 0)?;
    let on_end: bool = row.get(1)?;
    let has_after: bool = row.get(2)?;
    let after: String = row.get(3)?;
    let ordinal: u32 = row.get(4)?;
    let value: f64 = row.get(5)?;
    Ok(ClockRead {
        key: ClockKey {
            source,
            on_end,
            after: has_after.then_some(after),
            ordinal,
        },
        value,
    })
}

fn decode_metadata_update(row: &Row<'_>) -> rusqlite::Result<MetadataUpdate> {
    Ok(MetadataUpdate {
        sequence: get_u64(row, 0)?,
        at: row.get(1)?,
        on_end: row.get(2)?,
        step: row.get(3)?,
        after: row.get(4)?,
        ordinal: row.get(5)?,
        change: json::get(row, 6)?,
    })
}

fn decode_pool_place(row: &Row<'_>) -> rusqlite::Result<PoolPlace> {
    Ok(PoolPlace {
        pool: row.get(0)?,
        run: RunId::new(row.get::<_, String>(1)?),
        call: row.get(2)?,
        held: row.get(3)?,
    })
}

fn decode_concurrency_place(row: &Row<'_>) -> rusqlite::Result<ConcurrencyPlace> {
    Ok(ConcurrencyPlace {
        workflow: row.get(0)?,
        run: RunId::new(row.get::<_, String>(1)?),
        held: row.get(2)?,
    })
}

fn decode_store_entry(row: &Row<'_>) -> rusqlite::Result<StoreEntry> {
    Ok(StoreEntry {
        key: row.get(0)?,
        value: json::get(row, 1)?,
        revision: get_u64(row, 2)?,
        writer: row.get::<_, Option<String>>(3)?.map(RunId::new),
        updated_at: row.get(4)?,
    })
}

fn decode_timer(row: &Row<'_>) -> rusqlite::Result<Timer> {
    let kind = row.get_ref(0)?.as_str()?;
    let owner: String = row.get(1)?;
    let subkey: String = row.get(2)?;
    let due_at: i64 = row.get(3)?;
    let target = match kind {
        "call" => TimerTarget::Call {
            run: RunId::new(owner),
            call: subkey,
        },
        "resume" => TimerTarget::Resume {
            run: RunId::new(owner),
        },
        "trigger" => TimerTarget::Trigger {
            workflow: owner,
            trigger: subkey,
        },
        other => {
            return Err(invalid_text(
                0,
                format!("unknown workflow timer kind `{other}`"),
            ));
        }
    };
    Ok(Timer { target, due_at })
}

fn decode_waiting_agent_output(row: &Row<'_>) -> rusqlite::Result<WaitingAgentOutput> {
    Ok(WaitingAgentOutput {
        thread_id: ThreadId::new(row.get::<_, String>(0)?),
        run_id: RunId::new(row.get::<_, String>(1)?),
        step: row.get(2)?,
        output_schema: json::get(row, 3)?,
        submitted_value: json::get_optional(row, 4)?,
        submitted_at: get_optional_timestamp(row, 5)?,
    })
}
