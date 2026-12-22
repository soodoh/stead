//! The dedupe table: the response to each mutating request, for [`DEDUPE_WINDOW`].

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, params};
use stead_protocol::Timestamp;
use stead_protocol::request::{DEDUPE_WINDOW, Outcome};
use stead_protocol::server::{DedupeKey, Principal, RecordedResponse};

use super::WriteTx;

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
                    outcome: serde_json::from_str(row.get_ref(1)?.as_str()?).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(1, Type::Text, Box::new(error))
                    })?,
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
    let window = i64::try_from(DEDUPE_WINDOW.as_millis()).expect("24 hours fit");
    tx.prepare_cached("DELETE FROM dedupe WHERE recorded_at <= ?1")?
        .execute([now.unix_millis() - window])?;
    if let Some(recorded) = recorded(tx, key)? {
        return Ok(recorded.outcome);
    }
    let outcome = apply(tx)?;
    let json = serde_json::to_string(&outcome)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    tx.prepare_cached(
        "INSERT INTO dedupe (principal, client_request_id, recorded_at, outcome)
         VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![
        principal(key),
        key.client_request_id.to_string(),
        now.unix_millis(),
        json
    ])?;
    Ok(outcome)
}

fn principal(key: &DedupeKey) -> String {
    match key.principal {
        Principal::Local => "local".to_owned(),
        Principal::Device(id) => id.to_string(),
    }
}
