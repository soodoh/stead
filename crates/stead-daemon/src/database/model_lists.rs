//! Cached model lists and effort levels per Harness profile (#767).

use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_harness::HarnessModel;
use stead_protocol::Timestamp;
use stead_protocol::harness::ModelListError;

use super::{WriteTx, get_timestamp, json};

/// A Harness profile's cached model list and last read status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredModelList {
    /// The profile's slug.
    pub profile: String,
    /// The Harness id the cached list belongs to, or empty when only sign-in state exists.
    pub harness: String,
    /// SHA-256 fingerprint of launch-affecting profile settings when `models` was read.
    pub fingerprint: Option<String>,
    /// Harness version reported when `models` was read, if known.
    pub harness_version: Option<String>,
    /// The models reported by the Harness, or `None` if no list has been read yet.
    pub models: Option<Vec<HarnessModel>>,
    /// The Harness's default model id, if known.
    pub default_model: Option<String>,
    /// When `models` was read, or `None` if no list has been read yet.
    pub read_at: Option<Timestamp>,
    /// Sanitized error from the latest failed read, if any.
    pub last_error: Option<ModelListError>,
    /// Monotonically increasing counter bumped on each sign-in invalidation.
    pub sign_in_generation: i64,
    /// Number of sign-in Terminals currently open for this profile.
    pub active_sign_ins: i64,
    /// Whether a sign-in invalidated this cache entry so the next read re-probes the Harness.
    pub invalidated: bool,
}

/// Reads the cached model list row for `profile`, if any.
pub fn get(connection: &Connection, profile: &str) -> rusqlite::Result<Option<StoredModelList>> {
    connection
        .prepare_cached(
            "SELECT profile, harness, fingerprint, harness_version, models, default_model,
                    read_at, last_error, sign_in_generation, active_sign_ins, invalidated
             FROM model_lists
             WHERE profile = ?1",
        )?
        .query_row([profile], decode)
        .optional()
}

/// A freshly read model list to store in `model_lists`.
pub struct ModelListSnapshot<'a> {
    /// The profile's slug.
    pub profile: &'a str,
    /// The Harness id the list belongs to.
    pub harness: &'a str,
    /// SHA-256 fingerprint of launch-affecting profile settings when `models` was read.
    pub fingerprint: Option<&'a str>,
    /// Harness version reported when `models` was read, if known.
    pub harness_version: Option<&'a str>,
    /// The models reported by the Harness.
    pub models: &'a [HarnessModel],
    /// The Harness's default model id, if known.
    pub default_model: Option<&'a str>,
    /// When `models` was read.
    pub read_at: Timestamp,
    /// The `sign_in_generation` captured before a probed read began, or `None` for a live ACP
    /// session report (which matches the row's current `sign_in_generation`). If a sign-in
    /// incremented the generation (or is still open) while the read ran, the list is stored with
    /// `invalidated = 1` so the next request re-reads the signed-in list.
    pub expected_generation: Option<i64>,
}

/// Stores a successfully read model list, clearing any prior error and marking the row fresh only
/// if no sign-in invalidated or stayed open since `snapshot.expected_generation`.
///
/// Returns `true` when the stored row is fresh (`invalidated == 0`), or `false` when a sign-in
/// started or completed while this read was in flight so the row remains invalidated.
pub fn record_success(
    tx: &mut WriteTx<'_>,
    snapshot: &ModelListSnapshot<'_>,
) -> rusqlite::Result<bool> {
    let expected_gen = snapshot.expected_generation.unwrap_or(0);
    tx.prepare_cached(
        "INSERT INTO model_lists
            (profile, harness, fingerprint, harness_version, models, default_model, read_at,
             last_error, sign_in_generation, active_sign_ins, invalidated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, 0, 0)
         ON CONFLICT(profile) DO UPDATE SET
            harness = excluded.harness,
            fingerprint = excluded.fingerprint,
            harness_version = excluded.harness_version,
            models = excluded.models,
            default_model = excluded.default_model,
            read_at = excluded.read_at,
            last_error = NULL,
            invalidated = CASE
                WHEN (?9 OR model_lists.sign_in_generation = ?8)
                     AND model_lists.active_sign_ins = 0
                    THEN 0
                ELSE 1
            END",
    )?
    .execute(params![
        snapshot.profile,
        snapshot.harness,
        snapshot.fingerprint,
        snapshot.harness_version,
        json::encode(&snapshot.models)?,
        snapshot.default_model,
        snapshot.read_at.unix_millis(),
        expected_gen,
        snapshot.expected_generation.is_none(),
    ])?;
    let invalidated: i64 = tx
        .prepare_cached("SELECT invalidated FROM model_lists WHERE profile = ?1")?
        .query_row([snapshot.profile], |row| row.get(0))?;
    Ok(invalidated == 0)
}

/// Records a failed model-list read for `profile`.
///
/// If a list was already cached for the same `harness`, the cached `models`, `default_model`,
/// `read_at`, `fingerprint`, `harness_version`, `sign_in_generation`, `active_sign_ins`, and
/// `invalidated` flag are preserved. When `same_context` is `false` and the existing row already
/// holds a cached list (for example, a read failed after switching settings to a different
/// fingerprint), the existing row's `last_error` is left untouched so reverting to the cached
/// settings does not surface the other context's error. If no row exists or the profile switched
/// to another Harness, an empty row with `last_error` is written without disturbing sign-in
/// generation or active sign-in tracking.
pub fn record_failure(
    tx: &mut WriteTx<'_>,
    profile: &str,
    harness: &str,
    same_context: bool,
    error: &ModelListError,
) -> rusqlite::Result<()> {
    let encoded_error = json::encode(error)?;
    let existing = get(tx, profile)?;
    if let Some(row) = existing
        && row.harness == harness
    {
        if row.read_at.is_none() || same_context {
            tx.prepare_cached("UPDATE model_lists SET last_error = ?2 WHERE profile = ?1")?
                .execute(params![profile, encoded_error])?;
        }
    } else {
        tx.prepare_cached(
            "INSERT INTO model_lists
                (profile, harness, fingerprint, harness_version, models, default_model, read_at,
                 last_error, sign_in_generation, active_sign_ins, invalidated)
             VALUES (?1, ?2, NULL, NULL, NULL, NULL, NULL, ?3, 0, 0, 0)
             ON CONFLICT(profile) DO UPDATE SET
                harness = excluded.harness,
                fingerprint = NULL,
                harness_version = NULL,
                models = NULL,
                default_model = NULL,
                read_at = NULL,
                last_error = excluded.last_error",
        )?
        .execute(params![profile, harness, encoded_error])?;
    }
    Ok(())
}

/// Stores the latest model list reported by a live generic ACP session for `snapshot.profile`.
///
/// When `snapshot.default_model` is `None` (for example from a resumed session that cannot tell
/// the agent's default), an earlier `default_model` for the same Harness and settings fingerprint
/// is retained if it still appears in `snapshot.models`.
pub fn record_session_models(
    tx: &mut WriteTx<'_>,
    snapshot: &ModelListSnapshot<'_>,
) -> rusqlite::Result<()> {
    let existing = get(tx, snapshot.profile)?;
    let preserved_default = if snapshot.default_model.is_some() {
        None
    } else {
        existing.and_then(|existing| {
            let same_context = existing.harness == snapshot.harness
                && existing.fingerprint.as_deref() == snapshot.fingerprint;
            same_context
                .then_some(existing.default_model)
                .flatten()
                .filter(|id| snapshot.models.iter().any(|model| model.id == *id))
        })
    };
    let effective_default = snapshot.default_model.or(preserved_default.as_deref());
    record_success(
        tx,
        &ModelListSnapshot {
            default_model: effective_default,
            harness_version: None,
            expected_generation: None,
            ..*snapshot
        },
    )?;
    Ok(())
}

/// Records that a sign-in Terminal has opened for `profile`, upserting a placeholder row if none
/// exists yet so a crash mid-sign-in can still invalidate `profile` on recovery.
pub fn sign_in_started(tx: &mut WriteTx<'_>, profile: &str) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO model_lists (profile, harness, active_sign_ins)
         VALUES (?1, '', 1)
         ON CONFLICT(profile) DO UPDATE SET
            active_sign_ins = active_sign_ins + 1",
    )?
    .execute([profile])?;
    Ok(())
}

/// Records that a sign-in Terminal for `profile` has ended: increments `sign_in_generation` and
/// marks `invalidated = 1` (upserting a row if none exists yet so an in-flight read cannot erase
/// the invalidation), and decrements `active_sign_ins`.
pub fn sign_in_ended(tx: &mut WriteTx<'_>, profile: &str) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO model_lists
            (profile, harness, sign_in_generation, active_sign_ins, invalidated)
         VALUES (?1, '', 1, 0, 1)
         ON CONFLICT(profile) DO UPDATE SET
            sign_in_generation = sign_in_generation + 1,
            active_sign_ins = MAX(active_sign_ins - 1, 0),
            invalidated = 1",
    )?
    .execute([profile])?;
    Ok(())
}

/// Invalidates every profile that still had an active sign-in Terminal when Steady last stopped
/// unexpectedly, resetting `active_sign_ins` back to `0`.
pub fn invalidate_active_sign_ins(tx: &mut WriteTx<'_>) -> rusqlite::Result<()> {
    let has_table: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'model_lists')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(());
    }
    tx.prepare_cached(
        "UPDATE model_lists
         SET sign_in_generation = sign_in_generation + 1,
             active_sign_ins = 0,
             invalidated = 1
         WHERE active_sign_ins > 0",
    )?
    .execute([])?;
    Ok(())
}

/// Moves any cached model list and sign-in generation row from `from` to `to` when a profile is
/// renamed in settings.
pub fn rename_profile(tx: &mut WriteTx<'_>, from: &str, to: &str) -> rusqlite::Result<()> {
    if from == to {
        return Ok(());
    }
    tx.prepare_cached("DELETE FROM model_lists WHERE profile = ?1")?
        .execute([to])?;
    tx.prepare_cached("UPDATE model_lists SET profile = ?2 WHERE profile = ?1")?
        .execute(params![from, to])?;
    Ok(())
}

fn decode(row: &Row<'_>) -> rusqlite::Result<StoredModelList> {
    let read_at = match row.get::<_, Option<i64>>(6)? {
        Some(_) => Some(get_timestamp(row, 6)?),
        None => None,
    };
    let invalidated: i64 = row.get(10)?;
    Ok(StoredModelList {
        profile: row.get(0)?,
        harness: row.get(1)?,
        fingerprint: row.get(2)?,
        harness_version: row.get(3)?,
        models: json::get_optional(row, 4)?,
        default_model: row.get(5)?,
        read_at,
        last_error: json::get_optional(row, 7)?,
        sign_in_generation: row.get(8)?,
        active_sign_ins: row.get(9)?,
        invalidated: invalidated != 0,
    })
}
