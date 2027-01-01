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
    /// The Harness id the cached list belongs to.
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
    /// Whether a sign-in invalidated this cache entry so the next read re-probes the Harness.
    pub invalidated: bool,
}

/// Reads the cached model list row for `profile`, if any.
pub fn get(connection: &Connection, profile: &str) -> rusqlite::Result<Option<StoredModelList>> {
    connection
        .prepare_cached(
            "SELECT profile, harness, fingerprint, harness_version, models, default_model,
                    read_at, last_error, invalidated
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
}

/// Stores a successfully read model list, clearing any prior error and invalidation.
pub fn record_success(
    tx: &mut WriteTx<'_>,
    snapshot: &ModelListSnapshot<'_>,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO model_lists
            (profile, harness, fingerprint, harness_version, models, default_model, read_at,
             last_error, invalidated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 0)
         ON CONFLICT(profile) DO UPDATE SET
            harness = excluded.harness,
            fingerprint = excluded.fingerprint,
            harness_version = excluded.harness_version,
            models = excluded.models,
            default_model = excluded.default_model,
            read_at = excluded.read_at,
            last_error = NULL,
            invalidated = 0",
    )?
    .execute(params![
        snapshot.profile,
        snapshot.harness,
        snapshot.fingerprint,
        snapshot.harness_version,
        json::encode(&snapshot.models)?,
        snapshot.default_model,
        snapshot.read_at.unix_millis(),
    ])?;
    Ok(())
}

/// Records a failed model-list read for `profile`.
///
/// If a list was already cached for the same `harness`, the cached `models`, `default_model`,
/// `read_at`, `fingerprint`, `harness_version`, and `invalidated` flag are preserved. When
/// `same_context` is `false` and the existing row already holds a cached list (for example, a read
/// failed after switching settings to a different fingerprint), the existing row's `last_error` is
/// left untouched so reverting to the cached settings does not surface the other context's error.
/// If no row exists or the profile switched to another Harness, an empty row with `last_error` is
/// written.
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
                 last_error, invalidated)
             VALUES (?1, ?2, NULL, NULL, NULL, NULL, NULL, ?3, 0)
             ON CONFLICT(profile) DO UPDATE SET
                harness = excluded.harness,
                fingerprint = NULL,
                harness_version = NULL,
                models = NULL,
                default_model = NULL,
                read_at = NULL,
                last_error = excluded.last_error,
                invalidated = 0",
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
    let preserved_default = if snapshot.default_model.is_some() {
        None
    } else {
        get(tx, snapshot.profile)?.and_then(|existing| {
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
            ..*snapshot
        },
    )
}

/// Marks `profile`'s cached model list as invalidated (for example after a sign-in Terminal ends),
/// so the next `model_list` re-reads from the Harness while retaining the cached list on failure.
pub fn invalidate(tx: &mut WriteTx<'_>, profile: &str) -> rusqlite::Result<()> {
    tx.prepare_cached("UPDATE model_lists SET invalidated = 1 WHERE profile = ?1")?
        .execute([profile])?;
    Ok(())
}

/// Moves any cached model list row from `from` to `to` when a profile is renamed in settings.
pub fn rename_profile(tx: &mut WriteTx<'_>, from: &str, to: &str) -> rusqlite::Result<()> {
    if from == to {
        return Ok(());
    }
    if get(tx, from)?.is_none() {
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
    let invalidated: i64 = row.get(8)?;
    Ok(StoredModelList {
        profile: row.get(0)?,
        harness: row.get(1)?,
        fingerprint: row.get(2)?,
        harness_version: row.get(3)?,
        models: json::get_optional(row, 4)?,
        default_model: row.get(5)?,
        read_at,
        last_error: json::get_optional(row, 7)?,
        invalidated: invalidated != 0,
    })
}
