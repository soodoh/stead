//! SQLite persistence for single-use pairing codes, stored only as SHA-256 hashes.

use std::fmt::Write as _;

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use sha2::{Digest, Sha256};
use stead_protocol::pairing::{
    MAX_WRONG_PAIRING_ATTEMPTS, OutstandingPairingCode, PairingCode, PairingCodeRef,
};
use stead_protocol::server::{NewDevice, StoredPairingCode};
use stead_protocol::{Timestamp, Ulid};

use super::{WriteTx, devices, get_optional_timestamp, get_timestamp};

/// Domain separator prefixed before hashing a canonical pairing code with SHA-256.
const HASH_DOMAIN: &[u8] = b"stead-pairing-code-v1\n";

/// Lowercase hex SHA-256 of `code`, which is all that SQLite stores.
pub fn hash(code: &PairingCode) -> String {
    let mut hasher = Sha256::new();
    hasher.update(HASH_DOMAIN);
    hasher.update(code.as_str().as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Inserts a newly minted pairing code, storing only its SHA-256 hash.
pub fn insert(
    tx: &WriteTx<'_>,
    code_id: Ulid,
    code: &PairingCode,
    minted_at: Timestamp,
    expires_at: Timestamp,
    minted_by: Option<Ulid>,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO pairing_codes (id, code_hash, minted_at, expires_at, minted_by)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        code_id.to_string(),
        hash(code),
        minted_at.unix_millis(),
        expires_at.unix_millis(),
        minted_by.map(|id| id.to_string()),
    ])?;
    Ok(())
}

/// Looks up `code` for the protocol handshake. Returns `None` when Steady didn't mint it or it was
/// revoked.
pub fn lookup(
    connection: &Connection,
    code: &PairingCode,
) -> rusqlite::Result<Option<StoredPairingCode>> {
    connection
        .prepare_cached(
            "SELECT expires_at, wrong_attempts, used_at
             FROM pairing_codes
             WHERE code_hash = ?1 AND revoked_at IS NULL",
        )?
        .query_row([hash(code)], |row| {
            Ok(StoredPairingCode {
                expires_at: get_timestamp(row, 0)?,
                wrong_attempts: get_u32(row, 1)?,
                used: row.get::<_, Option<i64>>(2)?.is_some(),
            })
        })
        .optional()
}

/// Records one wrong pairing attempt against `code`, invalidating it once
/// [`MAX_WRONG_PAIRING_ATTEMPTS`] is reached. Does nothing when `code` isn't known or already
/// used/revoked.
pub fn record_wrong_attempt(tx: &mut WriteTx<'_>, code: &PairingCode) -> rusqlite::Result<()> {
    let updated: Option<(Ulid, u32)> = tx
        .prepare_cached(
            "UPDATE pairing_codes
             SET wrong_attempts = wrong_attempts + 1
             WHERE code_hash = ?1
               AND used_at IS NULL
               AND revoked_at IS NULL
               AND wrong_attempts < ?2
             RETURNING id, wrong_attempts",
        )?
        .query_row(
            params![hash(code), i64::from(MAX_WRONG_PAIRING_ATTEMPTS)],
            |row| Ok((parse_ulid(row, 0)?, get_u32(row, 1)?)),
        )
        .optional()?;
    if let Some((code_id, attempts)) = updated
        && attempts >= MAX_WRONG_PAIRING_ATTEMPTS
    {
        tx.pairing_code_invalidated(code_id);
    }
    Ok(())
}

/// Atomically re-checks that `code` is still outstanding at `now`, marks it used, and registers
/// `device` under `device_id`. Returns `None` without changing anything if `code` is no longer
/// outstanding.
pub fn consume_and_register(
    tx: &mut WriteTx<'_>,
    code: &PairingCode,
    device_id: Ulid,
    device: &NewDevice,
    last_route: Option<&str>,
    now: Timestamp,
) -> rusqlite::Result<Option<Ulid>> {
    let found = tx
        .prepare_cached(
            "SELECT id, expires_at, wrong_attempts, used_at, revoked_at
             FROM pairing_codes
             WHERE code_hash = ?1",
        )?
        .query_row([hash(code)], read_code_row)
        .optional()?;
    let Some(row) = found.filter(|row| row.is_outstanding(now)) else {
        return Ok(None);
    };
    tx.prepare_cached("UPDATE pairing_codes SET used_at = ?2 WHERE id = ?1")?
        .execute(params![row.id.to_string(), now.unix_millis()])?;
    devices::insert(tx, device_id, device, now, last_route)?;
    tx.pairing_code_invalidated(row.id);
    Ok(Some(device_id))
}

/// Lists every pairing code that is still outstanding at `now`, in minting order.
pub fn list_outstanding(
    connection: &Connection,
    now: Timestamp,
) -> rusqlite::Result<Vec<OutstandingPairingCode>> {
    connection
        .prepare_cached(
            "SELECT id, minted_at, expires_at
             FROM pairing_codes
             WHERE used_at IS NULL
               AND revoked_at IS NULL
               AND expires_at > ?1
               AND wrong_attempts < ?2
             ORDER BY position",
        )?
        .query_map(
            params![now.unix_millis(), i64::from(MAX_WRONG_PAIRING_ATTEMPTS)],
            |row| {
                Ok(OutstandingPairingCode {
                    id: parse_ulid(row, 0)?,
                    minted_at: get_timestamp(row, 1)?,
                    expires_at: get_timestamp(row, 2)?,
                })
            },
        )?
        .collect()
}

/// Revokes an outstanding pairing code named by `target`. Returns `false` when no such code is
/// outstanding at `now`.
pub fn revoke(
    tx: &mut WriteTx<'_>,
    target: &PairingCodeRef,
    now: Timestamp,
) -> rusqlite::Result<bool> {
    let found = match target {
        PairingCodeRef::Id { id } => tx
            .prepare_cached(
                "SELECT id, expires_at, wrong_attempts, used_at, revoked_at
                 FROM pairing_codes
                 WHERE id = ?1",
            )?
            .query_row([id.to_string()], read_code_row)
            .optional()?,
        PairingCodeRef::Code { code } => tx
            .prepare_cached(
                "SELECT id, expires_at, wrong_attempts, used_at, revoked_at
                 FROM pairing_codes
                 WHERE code_hash = ?1",
            )?
            .query_row([hash(code)], read_code_row)
            .optional()?,
    };
    let Some(row) = found.filter(|row| row.is_outstanding(now)) else {
        return Ok(false);
    };
    tx.prepare_cached("UPDATE pairing_codes SET revoked_at = ?2 WHERE id = ?1")?
        .execute(params![row.id.to_string(), now.unix_millis()])?;
    tx.pairing_code_invalidated(row.id);
    Ok(true)
}

/// Revokes every unused, unrevoked pairing code minted by `device_id`.
pub(super) fn revoke_minted_by(
    tx: &WriteTx<'_>,
    device_id: Ulid,
    now: Timestamp,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "UPDATE pairing_codes
         SET revoked_at = ?2
         WHERE minted_by = ?1 AND used_at IS NULL AND revoked_at IS NULL",
    )?
    .execute(params![device_id.to_string(), now.unix_millis()])?;
    Ok(())
}

struct CodeRow {
    id: Ulid,
    expires_at: Timestamp,
    wrong_attempts: u32,
    used_at: Option<Timestamp>,
    revoked_at: Option<Timestamp>,
}

impl CodeRow {
    fn is_outstanding(&self, now: Timestamp) -> bool {
        self.revoked_at.is_none()
            && StoredPairingCode {
                expires_at: self.expires_at,
                wrong_attempts: self.wrong_attempts,
                used: self.used_at.is_some(),
            }
            .is_outstanding(now)
    }
}

fn read_code_row(row: &Row<'_>) -> rusqlite::Result<CodeRow> {
    Ok(CodeRow {
        id: parse_ulid(row, 0)?,
        expires_at: get_timestamp(row, 1)?,
        wrong_attempts: get_u32(row, 2)?,
        used_at: get_optional_timestamp(row, 3)?,
        revoked_at: get_optional_timestamp(row, 4)?,
    })
}

fn parse_ulid(row: &Row<'_>, column: usize) -> rusqlite::Result<Ulid> {
    let text = row.get_ref(column)?.as_str()?;
    text.parse().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
    })
}

fn get_u32(row: &Row<'_>, column: usize) -> rusqlite::Result<u32> {
    let value: i64 = row.get(column)?;
    u32::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}
