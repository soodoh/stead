//! The Environment index's tables: the records as they are now, and the changes that made them
//! so, which clients resume through.
//!
//! One seq numbers every change, whatever its record's kind, from 1 with no gaps.

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::Timestamp;
use stead_protocol::environment_index::{
    INDEX_RETENTION, IndexChange, IndexRecord, IndexRecords, MAX_RECORD_LEN,
};
use stead_protocol::server::RecordedIndexChange;

use super::thread_log::{from_sql, to_sql};
use super::{WriteTx, get_timestamp, json};

/// Where the index stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    /// The seq of the last change, or 0 when there has been none.
    pub last_seq: u64,
    /// The seq of the oldest change that is kept, or 1 when there has been none.
    pub retained_from_seq: u64,
}

/// Why [`upsert`] refused a record: it takes more than [`MAX_RECORD_LEN`] bytes as JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordTooLarge;

/// Adds `record`, or replaces the whole record with its kind and key. Once `tx` commits, every
/// subscriber to the index is sent the change. When the record already is as given, there is no
/// change.
///
/// A record that is too large to send is refused, and changes nothing. It isn't a failure of the
/// database, so `tx` can still commit.
pub fn upsert(
    tx: &mut WriteTx<'_>,
    record: &IndexRecord,
    now: Timestamp,
) -> rusqlite::Result<Result<(), RecordTooLarge>> {
    if json::encode(record)?.len() > MAX_RECORD_LEN {
        return Ok(Err(RecordTooLarge));
    }
    let IndexRecord { kind, key, value } = record;
    let value = json::encode(value)?;
    let changed = tx
        .prepare_cached(
            "INSERT INTO index_records (kind, key, value) VALUES (?1, ?2, ?3)
             ON CONFLICT (kind, key) DO UPDATE SET value = excluded.value
             WHERE value <> excluded.value",
        )?
        .execute([kind, key, &value])?;
    if changed > 0 {
        add_change(tx, kind, key, Some(&value), now)?;
    }
    Ok(Ok(()))
}

/// Removes the record with this kind and key. Once `tx` commits, every subscriber to the index
/// is sent the change. When there is no such record, there is no change.
pub fn delete(tx: &mut WriteTx<'_>, kind: &str, key: &str, now: Timestamp) -> rusqlite::Result<()> {
    let deleted = tx
        .prepare_cached("DELETE FROM index_records WHERE kind = ?1 AND key = ?2")?
        .execute([kind, key])?;
    if deleted > 0 {
        add_change(tx, kind, key, None, now)?;
    }
    Ok(())
}

/// Adds a change after every other: the record's new `value`, as JSON, or `None` when it was
/// removed. Then prunes the changes from [`INDEX_RETENTION`] or longer before `now`.
fn add_change(
    tx: &mut WriteTx<'_>,
    kind: &str,
    key: &str,
    value: Option<&str>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO index_changes (recorded_at, kind, key, value) VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![now.unix_millis(), kind, key, value])?;
    // Only up to the first change that is newer: the clock may have stepped back, and a change
    // must not go before an older one. One from a clock that was more than that far ahead
    // doesn't count, or nothing after it would go until its date is past. The change just added
    // is newer, so it always stays.
    let now = now.unix_millis();
    let retention = i64::try_from(INDEX_RETENTION.as_millis()).expect("7 days fit");
    tx.prepare_cached(
        "DELETE FROM index_changes WHERE seq < (
             SELECT seq FROM index_changes WHERE recorded_at > ?1 AND recorded_at < ?2
             ORDER BY seq LIMIT 1
         )",
    )?
    .execute([now - retention, now + retention])?;
    tx.changes.index = true;
    Ok(())
}

/// Where the index stands.
pub fn head(connection: &Connection) -> rusqlite::Result<Head> {
    connection
        .prepare_cached(
            "SELECT ifnull((SELECT max(seq) FROM index_changes), 0),
                 ifnull((SELECT min(seq) FROM index_changes), 1)",
        )?
        .query_row([], |row| {
            Ok(Head {
                last_seq: row.get(0).map(from_sql)?,
                retained_from_seq: row.get(1).map(from_sql)?,
            })
        })
}

/// Up to `limit` changes after `seq`, in order, or `None` when one of the changes after it is
/// no longer kept.
pub fn changes_after(
    connection: &Connection,
    seq: u64,
    limit: usize,
) -> rusqlite::Result<Option<Vec<RecordedIndexChange>>> {
    if seq.saturating_add(1) < head(connection)?.retained_from_seq {
        return Ok(None);
    }
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    connection
        .prepare_cached(
            "SELECT kind, key, value, seq, recorded_at FROM index_changes
             WHERE seq > ?1 ORDER BY seq LIMIT ?2",
        )?
        .query_map([to_sql(seq), limit], decode_change)?
        .collect::<rusqlite::Result<_>>()
        .map(Some)
}

/// The value of the record with this kind and key, if there is one.
pub fn get(
    connection: &Connection,
    kind: &str,
    key: &str,
) -> rusqlite::Result<Option<serde_json::Value>> {
    connection
        .prepare_cached("SELECT value FROM index_records WHERE kind = ?1 AND key = ?2")?
        .query_row([kind, key], |row| json::get(row, 0))
        .optional()
}

/// Every record, and the seq of the last change in them.
pub fn snapshot(connection: &Connection) -> rusqlite::Result<(u64, IndexRecords)> {
    let records = connection
        .prepare_cached("SELECT kind, key, value FROM index_records")?
        .query_map([], decode_record)?
        .collect::<rusqlite::Result<_>>()?;
    Ok((head(connection)?.last_seq, records))
}

fn decode_change(row: &Row<'_>) -> rusqlite::Result<RecordedIndexChange> {
    let change = if row.get_ref(2)? == ValueRef::Null {
        IndexChange::Delete {
            kind: row.get(0)?,
            key: row.get(1)?,
        }
    } else {
        IndexChange::Upsert {
            record: decode_record(row)?,
        }
    };
    Ok(RecordedIndexChange {
        seq: row.get(3).map(from_sql)?,
        recorded_at: get_timestamp(row, 4)?,
        change,
    })
}

/// Decodes the first three columns: a kind, a key and a value.
fn decode_record(row: &Row<'_>) -> rusqlite::Result<IndexRecord> {
    Ok(IndexRecord {
        kind: row.get(0)?,
        key: row.get(1)?,
        value: json::get(row, 2)?,
    })
}
