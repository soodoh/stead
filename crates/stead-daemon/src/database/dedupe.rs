//! The dedupe table: the response to each mutating request, for [`DEDUPE_WINDOW`].

use rusqlite::{Connection, OptionalExtension, params};
use stead_protocol::Timestamp;
use stead_protocol::request::{DEDUPE_WINDOW, Outcome};
use stead_protocol::server::{DedupeKey, Principal, RecordedResponse};

use super::{WriteTx, json};

/// The response recorded for `key`, however long ago.
pub fn recorded(
    connection: &Connection,
    key: &DedupeKey,
) -> rusqlite::Result<Option<RecordedResponse>> {
    connection
        .prepare_cached(
            "SELECT recorded_at, outcome FROM dedupe
             WHERE principal = ?1 AND client_request_id = ?2",
        )?
        .query_row(
            params![principal(key), key.client_request_id.to_string()],
            |row| {
                let millis = row.get(0)?;
                Ok(RecordedResponse {
                    recorded_at: Timestamp::from_unix_millis(millis)
                        .ok_or(rusqlite::Error::IntegralValueOutOfRange(0, millis))?,
                    outcome: json::get(row, 1)?,
                })
            },
        )
        .optional()
}

/// Returns the response recorded for `key` within [`DEDUPE_WINDOW`] of `now`. When there is
/// none, runs `apply` and records what it returns in the same transaction.
///
/// It also deletes every response older than that.
pub fn once(
    tx: &mut WriteTx<'_>,
    key: &DedupeKey,
    now: Timestamp,
    apply: impl FnOnce(&mut WriteTx<'_>) -> rusqlite::Result<Outcome>,
) -> rusqlite::Result<Outcome> {
    if let Some(outcome) = current(tx, key, now)? {
        return Ok(outcome);
    }
    let outcome = apply(tx)?;
    record(tx, key, now, &outcome)?;
    Ok(outcome)
}

/// The response recorded for `key` within [`DEDUPE_WINDOW`] of `now`. It also deletes every
/// response older than that.
pub fn current(
    tx: &WriteTx<'_>,
    key: &DedupeKey,
    now: Timestamp,
) -> rusqlite::Result<Option<Outcome>> {
    let window = i64::try_from(DEDUPE_WINDOW.as_millis()).expect("24 hours fit");
    tx.prepare_cached("DELETE FROM dedupe WHERE recorded_at <= ?1")?
        .execute([now.unix_millis() - window])?;
    Ok(recorded(tx, key)?.map(|recorded| recorded.outcome))
}

/// Records `outcome` as the response for `key`, in place of any it has.
pub fn record(
    tx: &WriteTx<'_>,
    key: &DedupeKey,
    now: Timestamp,
    outcome: &Outcome,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO dedupe (principal, client_request_id, recorded_at, outcome)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![
        principal(key),
        key.client_request_id.to_string(),
        now.unix_millis(),
        json::encode(outcome)?
    ])?;
    Ok(())
}

fn principal(key: &DedupeKey) -> String {
    match key.principal {
        Principal::Local => "local".to_owned(),
        Principal::Device(id) => id.to_string(),
    }
}
