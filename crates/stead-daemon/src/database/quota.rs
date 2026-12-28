//! Multi-source quota readings (`quota_readings`) aggregated into per-billing-account `quota`
//! Environment index records ([`QuotaRecord`]).

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use stead_harness::launch::UsageWindow;
use stead_protocol::Timestamp;
use stead_protocol::environment_index::IndexRecord;
use stead_protocol::quota::{QUOTA_RECORD_KIND, QuotaRecord, QuotaSource, QuotaWindow};

use super::thread_log::{from_sql, to_sql};
use super::{WriteTx, environment_index, get_timestamp, json};
use crate::profile::Profiles;

/// Staleness threshold for Harness-reported quota (`usage_limit` and `rate_limits`): 15 minutes.
pub const HARNESS_STALE_AFTER_SECS: u64 = 15 * 60;

/// Fallback window name used when a Harness `usage_limit` event carries no limit name.
pub const FALLBACK_USAGE_LIMIT_WINDOW: &str = "usage_limit";

/// One source's stored quota reading for a billing account.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaReading {
    /// Billing account id (`profiles.<slug>.usage.account` or `<harness>:<home>`).
    pub account: String,
    /// Source of this reading.
    pub source: QuotaSource,
    /// Reported windows.
    pub windows: Vec<QuotaWindow>,
    /// When this reading was collected.
    pub updated_at: Timestamp,
    /// Seconds after `updated_at` before this reading becomes stale.
    pub stale_after_secs: u64,
}

/// Converts a Harness-layer [`UsageWindow`] (whole percent 0..=100) into a protocol
/// [`QuotaWindow`].
pub fn window_from_harness(window: UsageWindow) -> QuotaWindow {
    QuotaWindow {
        name: window.name,
        used: f64::from(window.used_percent),
        limit: 100.0,
        resets_at: window
            .resets_at
            .and_then(|ts| Timestamp::from_unix_millis(ts.unix_millis())),
    }
}

/// Internal persisted window carrying its own timestamp so merging one Harness window never
/// refreshes the staleness of unrelated windows from an earlier report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct StoredWindow {
    #[serde(flatten)]
    window: QuotaWindow,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<Timestamp>,
}

struct StoredReading {
    account: String,
    source: QuotaSource,
    windows: Vec<StoredWindow>,
    updated_at: Timestamp,
    stale_after_secs: u64,
}

/// Replaces the reading for `(reading.account, reading.source)` and republishes that account's
/// `quota` Environment index record.
pub fn replace_reading(
    tx: &mut WriteTx<'_>,
    reading: &QuotaReading,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let stored = StoredReading {
        account: reading.account.clone(),
        source: reading.source.clone(),
        windows: reading
            .windows
            .iter()
            .cloned()
            .map(|window| StoredWindow {
                window,
                updated_at: Some(reading.updated_at),
            })
            .collect(),
        updated_at: reading.updated_at,
        stale_after_secs: reading.stale_after_secs,
    };
    save_reading(tx, &stored)?;
    publish_account(tx, &reading.account, profiles, now)?;
    tx.quota_changed();
    Ok(())
}

/// Deletes the reading for `(account, source)` if present and republishes `account`.
pub fn delete_reading(
    tx: &mut WriteTx<'_>,
    account: &str,
    source: &QuotaSource,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let source_json = json::encode(source)?;
    let deleted = tx
        .prepare_cached("DELETE FROM quota_readings WHERE account = ?1 AND source = ?2")?
        .execute([account, &source_json])?;
    if deleted > 0 {
        publish_account(tx, account, profiles, now)?;
        tx.quota_changed();
    }
    Ok(())
}

/// Merges `incoming.windows` by window name into any existing reading for
/// `(incoming.account, incoming.source)`, preserving each surviving window's own timestamp so
/// unrelated older windows expire on schedule, and dropping any stale windows or fallback
/// `"usage_limit"` placeholder once real named windows arrive.
pub fn merge_windows(
    tx: &mut WriteTx<'_>,
    incoming: &QuotaReading,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let source_json = json::encode(&incoming.source)?;
    let existing: Option<(Vec<StoredWindow>, Timestamp, u64)> = tx
        .prepare_cached(
            "SELECT windows, updated_at, stale_after_secs
             FROM quota_readings
             WHERE account = ?1 AND source = ?2",
        )?
        .query_row([incoming.account.as_str(), &source_json], |row| {
            Ok((
                json::get(row, 0)?,
                get_timestamp(row, 1)?,
                from_sql(row.get(2)?),
            ))
        })
        .optional()?;
    let has_named_incoming = incoming
        .windows
        .iter()
        .any(|window| window.name != FALLBACK_USAGE_LIMIT_WINDOW);
    let mut windows: Vec<StoredWindow> = match existing {
        Some((prev_windows, prev_updated_at, prev_stale_after)) => prev_windows
            .into_iter()
            .filter(|stored| {
                let updated = stored.updated_at.unwrap_or(prev_updated_at);
                if is_stale(updated, prev_stale_after, now) {
                    return false;
                }
                if has_named_incoming && stored.window.name == FALLBACK_USAGE_LIMIT_WINDOW {
                    return false;
                }
                true
            })
            .collect(),
        None => Vec::new(),
    };
    let incoming_stored: Vec<StoredWindow> = incoming
        .windows
        .iter()
        .cloned()
        .map(|window| StoredWindow {
            window,
            updated_at: Some(incoming.updated_at),
        })
        .collect();
    merge_stored_window_list(&mut windows, incoming_stored);
    let stored = StoredReading {
        account: incoming.account.clone(),
        source: incoming.source.clone(),
        windows,
        updated_at: incoming.updated_at,
        stale_after_secs: incoming.stale_after_secs,
    };
    save_reading(tx, &stored)?;
    publish_account(tx, &incoming.account, profiles, now)?;
    tx.quota_changed();
    Ok(())
}

/// Replaces every reading reported by HTTP source `source_id`, removing accounts that the source
/// no longer reports and republishing every affected account's `quota` record.
pub fn replace_http_source(
    tx: &mut WriteTx<'_>,
    source_id: &str,
    accounts: Vec<(String, Vec<QuotaWindow>)>,
    updated_at: Timestamp,
    stale_after_secs: u64,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let source = QuotaSource::Http {
        id: source_id.to_owned(),
    };
    let source_json = json::encode(&source)?;
    let previous = accounts_for_source(tx, &source_json)?;
    let mut affected: BTreeSet<String> = previous.into_iter().collect();
    let incoming_accounts: BTreeSet<String> = accounts.iter().map(|(id, _)| id.clone()).collect();

    for old in affected.difference(&incoming_accounts) {
        tx.prepare_cached("DELETE FROM quota_readings WHERE account = ?1 AND source = ?2")?
            .execute([old.as_str(), source_json.as_str()])?;
    }
    for (account, windows) in accounts {
        affected.insert(account.clone());
        save_reading(
            tx,
            &StoredReading {
                account,
                source: source.clone(),
                windows: windows
                    .into_iter()
                    .map(|window| StoredWindow {
                        window,
                        updated_at: Some(updated_at),
                    })
                    .collect(),
                updated_at,
                stale_after_secs,
            },
        )?;
    }
    for account in &affected {
        publish_account(tx, account, profiles, now)?;
    }
    if !affected.is_empty() {
        tx.quota_changed();
    }
    Ok(())
}

/// Removes `AgyUsage` readings for accounts that no longer have an enabled `agy` profile and
/// republishes affected accounts.
pub fn prune_agy_accounts(
    tx: &mut WriteTx<'_>,
    active_accounts: &BTreeSet<String>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let source_json = json::encode(&QuotaSource::AgyUsage)?;
    let previous = accounts_for_source(tx, &source_json)?;
    let mut changed = false;
    for account in previous {
        if !active_accounts.contains(&account) {
            tx.prepare_cached("DELETE FROM quota_readings WHERE account = ?1 AND source = ?2")?
                .execute([account.as_str(), source_json.as_str()])?;
            publish_account(tx, &account, profiles, now)?;
            changed = true;
        }
    }
    if changed {
        tx.quota_changed();
    }
    Ok(())
}

/// Removes readings belonging to any HTTP source not in `active_ids` and republishes affected
/// accounts.
pub fn prune_http_sources(
    tx: &mut WriteTx<'_>,
    active_ids: &BTreeSet<String>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let rows: Vec<(String, String, QuotaSource)> = tx
        .prepare_cached("SELECT account, source FROM quota_readings")?
        .query_map([], |row| {
            let account: String = row.get(0)?;
            let raw: String = row.get(1)?;
            let source: QuotaSource = json::get(row, 1)?;
            Ok((account, raw, source))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut affected = BTreeSet::new();
    for (account, raw, source) in rows {
        if let QuotaSource::Http { id } = source
            && !active_ids.contains(&id)
        {
            tx.prepare_cached("DELETE FROM quota_readings WHERE account = ?1 AND source = ?2")?
                .execute([account.as_str(), raw.as_str()])?;
            affected.insert(account);
        }
    }
    for account in &affected {
        publish_account(tx, account, profiles, now)?;
    }
    if !affected.is_empty() {
        tx.quota_changed();
    }
    Ok(())
}

/// Republishes every account present in `quota_readings` (updating `stale` and `profiles`) and
/// deletes any `quota` index record whose readings are all gone.
pub fn publish_all(
    tx: &mut WriteTx<'_>,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let accounts: BTreeSet<String> = tx
        .prepare_cached("SELECT DISTINCT account FROM quota_readings")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    for account in &accounts {
        publish_account(tx, account, profiles, now)?;
    }
    let indexed: Vec<String> = tx
        .prepare_cached("SELECT key FROM index_records WHERE kind = ?1")?
        .query_map([QUOTA_RECORD_KIND], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    for key in indexed {
        if !accounts.contains(&key) {
            environment_index::delete(tx, QUOTA_RECORD_KIND, &key, now)?;
        }
    }
    Ok(())
}

/// The earliest timestamp `> now` when any currently-fresh reading or window becomes stale, if
/// any.
pub fn next_stale_at(
    connection: &Connection,
    now: Timestamp,
) -> rusqlite::Result<Option<Timestamp>> {
    let readings: Vec<StoredReading> = connection
        .prepare_cached(
            "SELECT account, source, windows, updated_at, stale_after_secs FROM quota_readings",
        )?
        .query_map([], decode_reading)?
        .collect::<rusqlite::Result<_>>()?;
    let now_ms = now.unix_millis();
    let mut earliest: Option<i64> = None;
    let mut consider = |updated_at: Timestamp, stale_after_secs: u64| {
        let stale_at = stale_at_millis(updated_at, stale_after_secs);
        if stale_at > now_ms {
            earliest = Some(earliest.map_or(stale_at, |cur| cur.min(stale_at)));
        }
    };
    for reading in readings {
        if reading.windows.is_empty() {
            consider(reading.updated_at, reading.stale_after_secs);
        } else {
            for stored in reading.windows {
                let ts = stored.updated_at.unwrap_or(reading.updated_at);
                consider(ts, reading.stale_after_secs);
            }
        }
    }
    Ok(earliest.and_then(Timestamp::from_unix_millis))
}

/// Whether any `quota` Environment index record would change if [`publish_all`] ran at `now`
/// (for example because a reading or window crossed its staleness threshold or profile
/// configuration changed).
pub fn index_needs_refresh(
    connection: &Connection,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let rows: Vec<StoredReading> = connection
        .prepare_cached(
            "SELECT account, source, windows, updated_at, stale_after_secs
             FROM quota_readings",
        )?
        .query_map([], decode_reading)?
        .collect::<rusqlite::Result<_>>()?;
    let mut by_account: BTreeMap<String, Vec<StoredReading>> = BTreeMap::new();
    for reading in rows {
        by_account
            .entry(reading.account.clone())
            .or_default()
            .push(reading);
    }
    let indexed: BTreeMap<String, String> = connection
        .prepare_cached("SELECT key, value FROM index_records WHERE kind = ?1")?
        .query_map([QUOTA_RECORD_KIND], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if indexed.len() != by_account.len() {
        return Ok(true);
    }
    for (account, readings) in by_account {
        let Some(record) = aggregate(&account, readings, profiles, now) else {
            return Ok(true);
        };
        let encoded =
            json::encode(&serde_json::to_value(&record).expect("QuotaRecord serializes"))?;
        if indexed.get(&account).map(String::as_str) != Some(encoded.as_str()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Aggregates every stored reading for `account` and upserts or deletes its `quota` Environment
/// index record.
pub fn publish_account(
    tx: &mut WriteTx<'_>,
    account: &str,
    profiles: &Profiles,
    now: Timestamp,
) -> rusqlite::Result<()> {
    let readings = readings_for_account(tx, account)?;
    let Some(record) = aggregate(account, readings, profiles, now) else {
        environment_index::delete(tx, QUOTA_RECORD_KIND, account, now)?;
        return Ok(());
    };
    let index_record = IndexRecord {
        kind: QUOTA_RECORD_KIND.to_owned(),
        key: account.to_owned(),
        value: serde_json::to_value(&record).expect("QuotaRecord serializes"),
    };
    if environment_index::upsert(tx, &index_record, now)?.is_err() {
        tracing::error!(
            %account,
            "the Quota record is too large for the Environment index"
        );
    }
    Ok(())
}

fn save_reading(tx: &mut WriteTx<'_>, reading: &StoredReading) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO quota_readings (account, source, windows, updated_at, stale_after_secs)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (account, source) DO UPDATE SET
             windows = excluded.windows,
             updated_at = excluded.updated_at,
             stale_after_secs = excluded.stale_after_secs",
    )?
    .execute(params![
        reading.account,
        json::encode(&reading.source)?,
        json::encode(&reading.windows)?,
        reading.updated_at.unix_millis(),
        to_sql(reading.stale_after_secs),
    ])?;
    Ok(())
}

fn accounts_for_source(
    connection: &Connection,
    source_json: &str,
) -> rusqlite::Result<Vec<String>> {
    connection
        .prepare_cached("SELECT account FROM quota_readings WHERE source = ?1")?
        .query_map([source_json], |row| row.get(0))?
        .collect()
}

fn readings_for_account(
    connection: &Connection,
    account: &str,
) -> rusqlite::Result<Vec<StoredReading>> {
    connection
        .prepare_cached(
            "SELECT account, source, windows, updated_at, stale_after_secs
             FROM quota_readings
             WHERE account = ?1",
        )?
        .query_map([account], decode_reading)?
        .collect()
}

fn decode_reading(row: &Row<'_>) -> rusqlite::Result<StoredReading> {
    Ok(StoredReading {
        account: row.get(0)?,
        source: json::get(row, 1)?,
        windows: json::get(row, 2)?,
        updated_at: get_timestamp(row, 3)?,
        stale_after_secs: from_sql(row.get(4)?),
    })
}

struct EffectiveReading {
    source: QuotaSource,
    windows: Vec<QuotaWindow>,
    updated_at: Timestamp,
    stale_after_secs: u64,
}

fn aggregate(
    account: &str,
    readings: Vec<StoredReading>,
    profiles: &Profiles,
    now: Timestamp,
) -> Option<QuotaRecord> {
    if readings.is_empty() {
        return None;
    }
    let mut fresh = Vec::new();
    let mut stale = Vec::new();
    for reading in readings {
        if reading.windows.is_empty() {
            let entry = EffectiveReading {
                source: reading.source,
                windows: Vec::new(),
                updated_at: reading.updated_at,
                stale_after_secs: reading.stale_after_secs,
            };
            if is_stale(reading.updated_at, reading.stale_after_secs, now) {
                stale.push(entry);
            } else {
                fresh.push(entry);
            }
            continue;
        }
        let mut fresh_windows = Vec::new();
        let mut max_fresh_at: Option<Timestamp> = None;
        let mut all_windows = Vec::with_capacity(reading.windows.len());
        for stored in reading.windows {
            let ts = stored.updated_at.unwrap_or(reading.updated_at);
            if !is_stale(ts, reading.stale_after_secs, now) {
                fresh_windows.push(stored.window.clone());
                max_fresh_at = Some(max_fresh_at.map_or(ts, |cur| cur.max(ts)));
            }
            all_windows.push(stored.window);
        }
        if let Some(updated_at) = max_fresh_at {
            fresh.push(EffectiveReading {
                source: reading.source,
                windows: fresh_windows,
                updated_at,
                stale_after_secs: reading.stale_after_secs,
            });
        } else {
            stale.push(EffectiveReading {
                source: reading.source,
                windows: all_windows,
                updated_at: reading.updated_at,
                stale_after_secs: reading.stale_after_secs,
            });
        }
    }

    let all_stale = fresh.is_empty();
    let mut active = if all_stale { stale } else { fresh };
    // Sort oldest to newest; tie-break Harness < AgyUsage < Http so richer HTTP data wins ties.
    active.sort_by(|a, b| {
        a.updated_at
            .cmp(&b.updated_at)
            .then_with(|| source_priority(&a.source).cmp(&source_priority(&b.source)))
            .then_with(|| source_label(&a.source).cmp(source_label(&b.source)))
    });
    let mut windows = Vec::new();
    for reading in &active {
        merge_window_list(&mut windows, reading.windows.clone());
    }
    let latest = active.last()?;
    Some(QuotaRecord {
        account: account.to_owned(),
        windows,
        source: latest.source.clone(),
        updated_at: latest.updated_at,
        stale_after_secs: latest.stale_after_secs,
        stale: all_stale,
        profiles: billing_profiles(profiles, account),
    })
}

/// Active profiles (enabled and either configured in `steady.toml` or offered on PATH) that bill
/// to `account`, sorted by slug.
fn billing_profiles(profiles: &Profiles, account: &str) -> Vec<String> {
    let mut slugs = BTreeSet::new();
    for profile in profiles.all() {
        if profiles.is_active(&profile) && profiles.billing_account(&profile) == account {
            slugs.insert(profile.slug);
        }
    }
    slugs.into_iter().collect()
}

fn merge_stored_window_list(target: &mut Vec<StoredWindow>, incoming: Vec<StoredWindow>) {
    let mut positions: BTreeMap<String, usize> = target
        .iter()
        .enumerate()
        .map(|(index, item)| (item.window.name.clone(), index))
        .collect();
    for item in incoming {
        if let Some(&index) = positions.get(&item.window.name) {
            target[index] = item;
        } else {
            positions.insert(item.window.name.clone(), target.len());
            target.push(item);
        }
    }
}

fn merge_window_list(target: &mut Vec<QuotaWindow>, incoming: Vec<QuotaWindow>) {
    let mut positions: BTreeMap<String, usize> = target
        .iter()
        .enumerate()
        .map(|(index, window)| (window.name.clone(), index))
        .collect();
    for window in incoming {
        if let Some(&index) = positions.get(&window.name) {
            target[index] = window;
        } else {
            positions.insert(window.name.clone(), target.len());
            target.push(window);
        }
    }
}

fn source_priority(source: &QuotaSource) -> u8 {
    match source {
        QuotaSource::Harness { .. } => 0,
        QuotaSource::AgyUsage => 1,
        QuotaSource::Http { .. } => 2,
        _ => 1,
    }
}

fn source_label(source: &QuotaSource) -> &str {
    match source {
        QuotaSource::Harness { harness } => harness.as_str(),
        QuotaSource::AgyUsage => "agy_usage",
        QuotaSource::Http { id } => id.as_str(),
        _ => "",
    }
}

fn stale_at_millis(updated_at: Timestamp, stale_after_secs: u64) -> i64 {
    let span = i64::try_from(stale_after_secs)
        .unwrap_or(i64::MAX)
        .saturating_mul(1000);
    updated_at.unix_millis().saturating_add(span)
}

fn is_stale(updated_at: Timestamp, stale_after_secs: u64, now: Timestamp) -> bool {
    now.unix_millis() >= stale_at_millis(updated_at, stale_after_secs)
}
