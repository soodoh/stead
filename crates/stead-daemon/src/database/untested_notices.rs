//! Remembers which Harness profiles have already been shown the untested-harness notice.

use rusqlite::{OptionalExtension, params};
use stead_harness::{Event, TestedVersionRange, UntestedHarnessNotice};

use super::{WriteTx, json};

const PREFIX: &str = "untested_harness_notice:";

/// Returns the one-time notice for `profile` running `harness_id` (`harness_name`) when `tested`
/// has no tested version range and this profile hasn't been shown it yet, recording that it has.
pub fn take(
    tx: &mut WriteTx<'_>,
    profile: &str,
    harness_id: &str,
    harness_name: &str,
    tested: &TestedVersionRange,
) -> rusqlite::Result<Option<Event>> {
    if *tested != TestedVersionRange::Untested {
        return Ok(None);
    }
    let key = key(profile, harness_id);
    let mut notice: UntestedHarnessNotice = tx
        .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
        .query_row([&key], |row| json::get(row, 0))
        .optional()?
        .unwrap_or_default();
    let Some(event) = notice.check(harness_name, tested) else {
        return Ok(None);
    };
    tx.prepare_cached("INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)")?
        .execute(params![key, json::encode(&notice)?])?;
    Ok(Some(event))
}

/// Moves every notice recorded for profile `from` to its new slug `to`.
pub fn rename_profile(tx: &mut WriteTx<'_>, from: &str, to: &str) -> rusqlite::Result<()> {
    let rows: Vec<(String, String)> = {
        let mut statement =
            tx.prepare_cached("SELECT key, value FROM meta WHERE substr(key, 1, ?1) = ?2")?;
        statement
            .query_map(params![PREFIX.len() as i64, PREFIX], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?
    };
    for (old_key, value) in rows {
        let Some(pair) = old_key.strip_prefix(PREFIX) else {
            continue;
        };
        let Ok((profile, harness_id)) = serde_json::from_str::<(String, String)>(pair) else {
            continue;
        };
        if profile != from {
            continue;
        }
        tx.prepare_cached("DELETE FROM meta WHERE key = ?1")?
            .execute([&old_key])?;
        let new_key = key(to, &harness_id);
        tx.prepare_cached("INSERT OR IGNORE INTO meta (key, value) VALUES (?1, ?2)")?
            .execute(params![new_key, value])?;
    }
    Ok(())
}

fn key(profile: &str, harness_id: &str) -> String {
    format!(
        "{PREFIX}{}",
        serde_json::to_string(&(profile, harness_id)).expect("strings are JSON")
    )
}
