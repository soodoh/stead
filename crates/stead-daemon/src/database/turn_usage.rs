//! Per-Turn token and cost usage stored in SQLite (`turn_usage`) for the Cost & tokens page
//! (#86). Usage is never written to the Thread log.

use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::Timestamp;
use stead_protocol::thread_log::ThreadId;

use super::thread_log::{from_sql, to_sql};
use super::{WriteTx, get_timestamp};

/// One persisted row of `turn_usage`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnUsageRow {
    /// The Thread that ran the Turn.
    pub thread_id: ThreadId,
    /// The Steady-assigned Turn id (or empty if no Turn was open when usage arrived).
    pub turn_id: String,
    /// When the Turn ended.
    pub ended_at: Timestamp,
    /// The Harness id (such as `"claude"`, `"pi"`, `"agy"`, or an ACP harness id).
    pub harness: String,
    /// The Harness profile slug that ran the Turn.
    pub profile: String,
    /// The billing account (`profiles.<slug>.usage.account`, or `<harness>:<home>`).
    pub billing_account: String,
    /// The Harness's name for the model, or empty when unknown.
    pub model: String,
    /// The Harness's name for the speed (such as `"standard"` or `"fast"`), or empty when unknown.
    pub speed: String,
    /// Non-cached input tokens.
    pub input_tokens: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read_tokens: u64,
    /// Input tokens written to the prompt cache.
    pub cache_write_tokens: u64,
    /// Output tokens (including reasoning).
    pub output_tokens: u64,
    /// Reported cost in billionths of [`cost_currency`](Self::cost_currency), when reported.
    pub cost_nanos: Option<u64>,
    /// ISO 4217 currency code for [`cost_nanos`](Self::cost_nanos), when reported.
    pub cost_currency: Option<String>,
}

/// Inserts (or updates on matching non-empty `(thread_id, turn_id)`) one `turn_usage` row.
///
/// Zero-token rows with a reported cost (such as Claude `/compact` or `aborted_streaming` Turns)
/// and empty `model`/`speed` values are kept verbatim.
pub fn record(tx: &mut WriteTx<'_>, row: &TurnUsageRow) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO turn_usage (
             thread_id, turn_id, ended_at, harness, profile, billing_account, model, speed,
             input_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
             cost_nanos, cost_currency
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT (thread_id, turn_id) WHERE turn_id <> '' DO UPDATE SET
             ended_at = excluded.ended_at,
             harness = excluded.harness,
             profile = excluded.profile,
             billing_account = excluded.billing_account,
             model = excluded.model,
             speed = excluded.speed,
             input_tokens = excluded.input_tokens,
             cache_read_tokens = excluded.cache_read_tokens,
             cache_write_tokens = excluded.cache_write_tokens,
             output_tokens = excluded.output_tokens,
             cost_nanos = excluded.cost_nanos,
             cost_currency = excluded.cost_currency",
    )?
    .execute(params![
        row.thread_id.as_str(),
        row.turn_id,
        row.ended_at.unix_millis(),
        row.harness,
        row.profile,
        row.billing_account,
        row.model,
        row.speed,
        to_sql(row.input_tokens),
        to_sql(row.cache_read_tokens),
        to_sql(row.cache_write_tokens),
        to_sql(row.output_tokens),
        row.cost_nanos.map(to_sql),
        row.cost_currency,
    ])?;
    Ok(())
}

/// Every `turn_usage` row for `thread_id`, oldest first.
pub fn by_thread(
    connection: &Connection,
    thread_id: &ThreadId,
) -> rusqlite::Result<Vec<TurnUsageRow>> {
    connection
        .prepare_cached(
            "SELECT thread_id, turn_id, ended_at, harness, profile, billing_account, model, speed,
                    input_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
                    cost_nanos, cost_currency
             FROM turn_usage
             WHERE thread_id = ?1
             ORDER BY id",
        )?
        .query_map([thread_id.as_str()], decode)?
        .collect()
}

/// Every `turn_usage` row whose `ended_at` falls in `[start, end)`, oldest first.
pub fn in_range(
    connection: &Connection,
    start: Timestamp,
    end: Timestamp,
) -> rusqlite::Result<Vec<TurnUsageRow>> {
    connection
        .prepare_cached(
            "SELECT thread_id, turn_id, ended_at, harness, profile, billing_account, model, speed,
                    input_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
                    cost_nanos, cost_currency
             FROM turn_usage
             WHERE ended_at >= ?1 AND ended_at < ?2
             ORDER BY ended_at, id",
        )?
        .query_map(params![start.unix_millis(), end.unix_millis()], decode)?
        .collect()
}

/// The most recent non-empty `model` recorded for `(thread_id, profile)`, if any.
pub fn latest_model_for_profile(
    connection: &Connection,
    thread_id: &ThreadId,
    profile: &str,
) -> rusqlite::Result<Option<String>> {
    connection
        .prepare_cached(
            "SELECT model FROM turn_usage
             WHERE thread_id = ?1 AND profile = ?2 AND trim(model) <> ''
             ORDER BY id DESC
             LIMIT 1",
        )?
        .query_row(params![thread_id.as_str(), profile], |row| row.get(0))
        .optional()
}

/// Every `turn_usage` row in the database, oldest first.
pub fn all(connection: &Connection) -> rusqlite::Result<Vec<TurnUsageRow>> {
    connection
        .prepare_cached(
            "SELECT thread_id, turn_id, ended_at, harness, profile, billing_account, model, speed,
                    input_tokens, cache_read_tokens, cache_write_tokens, output_tokens,
                    cost_nanos, cost_currency
             FROM turn_usage
             ORDER BY id",
        )?
        .query_map([], decode)?
        .collect()
}

fn decode(row: &Row<'_>) -> rusqlite::Result<TurnUsageRow> {
    let cost_nanos: Option<i64> = row.get(12)?;
    Ok(TurnUsageRow {
        thread_id: ThreadId::new(row.get::<_, String>(0)?),
        turn_id: row.get(1)?,
        ended_at: get_timestamp(row, 2)?,
        harness: row.get(3)?,
        profile: row.get(4)?,
        billing_account: row.get(5)?,
        model: row.get(6)?,
        speed: row.get(7)?,
        input_tokens: from_sql(row.get(8)?),
        cache_read_tokens: from_sql(row.get(9)?),
        cache_write_tokens: from_sql(row.get(10)?),
        output_tokens: from_sql(row.get(11)?),
        cost_nanos: cost_nanos.map(from_sql),
        cost_currency: row.get(13)?,
    })
}
