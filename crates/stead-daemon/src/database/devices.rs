//! SQLite persistence for paired Devices: identity, Ed25519 public key, role, throttled
//! last-seen / last-Route updates, revocation, and Web Push subscription fields (#140).

use std::collections::BTreeMap;
use std::time::Duration;

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use stead_protocol::pairing::{Device, DeviceName};
use stead_protocol::server::{NewDevice, RegisteredDevice};
use stead_protocol::{Ed25519PublicKey, Timestamp, Ulid};

use super::{WriteTx, get_optional_timestamp, get_timestamp, json, pairing_codes};

/// Minimum interval between `last_seen_at` / `last_route` writes for the same Device.
pub const LAST_SEEN_THROTTLE: Duration = Duration::from_secs(60);

/// What Steady needs when authenticating a Device, plus its last recorded seen time for
/// throttling updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceAuth {
    /// Public key and revocation state for the protocol handshake.
    pub registered: RegisteredDevice,
    /// When the Device was last recorded as connected, if ever.
    pub last_seen_at: Option<Timestamp>,
}

/// What happened when revoking a Device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevokeResult {
    /// The Device was active and is now revoked.
    Revoked,
    /// The Device was already revoked; nothing changed.
    AlreadyRevoked,
    /// No Device with this id exists.
    Unknown,
}

/// A browser Device's Web Push subscription and per-kind switches (#140).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushSubscription {
    /// The push service endpoint URL.
    pub endpoint: String,
    /// The client's P-256 ECDH public key (`p256dh`).
    pub p256dh: String,
    /// The client's Web Push authentication secret (`auth`).
    pub auth: String,
    /// The origin the Device subscribed from, if recorded.
    pub origin: Option<String>,
    /// Per-kind notification switches (`notification_kind -> bool`), if set.
    pub kinds: Option<BTreeMap<String, bool>>,
    /// The last Web Push delivery error for this Device, if any.
    pub last_error: Option<String>,
}

/// Looks up the Device with `device_id` for authentication or revocation checks.
pub fn auth(connection: &Connection, device_id: Ulid) -> rusqlite::Result<Option<DeviceAuth>> {
    connection
        .prepare_cached("SELECT public_key, revoked_at, last_seen_at FROM devices WHERE id = ?1")?
        .query_row([device_id.to_string()], |row| {
            let public_key = parse_text::<Ed25519PublicKey>(row, 0)?;
            let revoked = row.get::<_, Option<i64>>(1)?.is_some();
            let last_seen_at = get_optional_timestamp(row, 2)?;
            Ok(DeviceAuth {
                registered: RegisteredDevice {
                    public_key,
                    revoked,
                },
                last_seen_at,
            })
        })
        .optional()
}

/// Whether `device_id` exists and has not been revoked.
pub fn is_active(connection: &Connection, device_id: Ulid) -> rusqlite::Result<bool> {
    let found: Option<i64> = connection
        .prepare_cached("SELECT 1 FROM devices WHERE id = ?1 AND revoked_at IS NULL")?
        .query_row([device_id.to_string()], |row| row.get(0))
        .optional()?;
    Ok(found.is_some())
}

/// Inserts a newly paired Device, setting its initial `last_seen_at` and `last_route`.
pub fn insert(
    tx: &WriteTx<'_>,
    device_id: Ulid,
    device: &NewDevice,
    paired_at: Timestamp,
    last_route: Option<&str>,
) -> rusqlite::Result<()> {
    tx.prepare_cached(
        "INSERT INTO devices (
             id, name, client_kind, public_key, role, paired_at, last_seen_at, last_route
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)",
    )?
    .execute(params![
        device_id.to_string(),
        device.name.as_str(),
        json::encode(&device.client_kind)?,
        device.public_key.to_string(),
        json::encode(&device.role)?,
        paired_at.unix_millis(),
        last_route,
    ])?;
    Ok(())
}

/// Lists every paired Device that has not been revoked, in pairing order.
pub fn list_active(connection: &Connection) -> rusqlite::Result<Vec<Device>> {
    connection
        .prepare_cached(
            "SELECT id, name, client_kind, role, paired_at, last_seen_at, last_route,
                    push_endpoint, push_p256dh, push_auth
             FROM devices
             WHERE revoked_at IS NULL
             ORDER BY position",
        )?
        .query_map([], |row| {
            let push_endpoint: Option<String> = row.get(7)?;
            let push_p256dh: Option<String> = row.get(8)?;
            let push_auth: Option<String> = row.get(9)?;
            Ok(Device {
                id: parse_text(row, 0)?,
                name: parse_text::<DeviceName>(row, 1)?,
                client_kind: json::get(row, 2)?,
                role: json::get(row, 3)?,
                paired_at: get_timestamp(row, 4)?,
                last_seen_at: get_optional_timestamp(row, 5)?,
                last_route: row.get(6)?,
                push_enabled: push_endpoint.is_some()
                    && push_p256dh.is_some()
                    && push_auth.is_some(),
            })
        })?
        .collect()
}

/// Updates `last_seen_at` and `last_route` for an active Device if at least [`LAST_SEEN_THROTTLE`]
/// has elapsed since the previous recorded write (or none was recorded).
///
/// Returns the Device's recorded `last_seen_at` after this call, or `None` if the Device does not
/// exist or is revoked.
pub fn touch_last_seen(
    tx: &WriteTx<'_>,
    device_id: Ulid,
    now: Timestamp,
    last_route: Option<&str>,
) -> rusqlite::Result<Option<Timestamp>> {
    let throttle_ms = i64::try_from(LAST_SEEN_THROTTLE.as_millis()).expect("1 minute fits in i64");
    let id = device_id.to_string();
    let updated = tx
        .prepare_cached(
            "UPDATE devices
             SET last_seen_at = ?2, last_route = ?3
             WHERE id = ?1
               AND revoked_at IS NULL
               AND (last_seen_at IS NULL OR ?2 - last_seen_at >= ?4)",
        )?
        .execute(params![id, now.unix_millis(), last_route, throttle_ms])?;
    if updated > 0 {
        return Ok(Some(now));
    }
    tx.prepare_cached("SELECT last_seen_at FROM devices WHERE id = ?1 AND revoked_at IS NULL")?
        .query_row([id], |row| get_optional_timestamp(row, 0))
        .optional()
        .map(Option::flatten)
}

/// Marks `device_id` revoked, deletes any stored Web Push subscription and switches, and revokes
/// every outstanding pairing code that `device_id` minted.
pub fn revoke(
    tx: &mut WriteTx<'_>,
    device_id: Ulid,
    now: Timestamp,
) -> rusqlite::Result<RevokeResult> {
    let id = device_id.to_string();
    let found: Option<Option<i64>> = tx
        .prepare_cached("SELECT revoked_at FROM devices WHERE id = ?1")?
        .query_row([&id], |row| row.get(0))
        .optional()?;
    match found {
        None => Ok(RevokeResult::Unknown),
        Some(Some(_)) => Ok(RevokeResult::AlreadyRevoked),
        Some(None) => {
            tx.prepare_cached(
                "UPDATE devices
                 SET revoked_at = ?2,
                     push_endpoint = NULL,
                     push_p256dh = NULL,
                     push_auth = NULL,
                     push_origin = NULL,
                     push_kinds = NULL,
                     push_last_error = NULL
                 WHERE id = ?1",
            )?
            .execute(params![&id, now.unix_millis()])?;
            pairing_codes::revoke_minted_by(tx, device_id, now)?;
            tx.device_revoked(device_id);
            Ok(RevokeResult::Revoked)
        }
    }
}

/// Stores or replaces the Web Push subscription and per-kind switches on an active Device.
/// Returns `true` if the Device exists and is active.
pub fn set_push_subscription(
    tx: &WriteTx<'_>,
    device_id: Ulid,
    subscription: &PushSubscription,
) -> rusqlite::Result<bool> {
    let updated = tx
        .prepare_cached(
            "UPDATE devices
             SET push_endpoint = ?2,
                 push_p256dh = ?3,
                 push_auth = ?4,
                 push_origin = ?5,
                 push_kinds = ?6,
                 push_last_error = ?7
             WHERE id = ?1 AND revoked_at IS NULL",
        )?
        .execute(params![
            device_id.to_string(),
            subscription.endpoint,
            subscription.p256dh,
            subscription.auth,
            subscription.origin,
            json::encode_optional(subscription.kinds.as_ref())?,
            subscription.last_error,
        ])?;
    Ok(updated > 0)
}

/// Reads the stored Web Push subscription for `device_id`, if one is stored.
pub fn push_subscription(
    connection: &Connection,
    device_id: Ulid,
) -> rusqlite::Result<Option<PushSubscription>> {
    let row = connection
        .prepare_cached(
            "SELECT push_endpoint, push_p256dh, push_auth, push_origin, push_kinds, push_last_error
             FROM devices
             WHERE id = ?1",
        )?
        .query_row([device_id.to_string()], |row| {
            let endpoint: Option<String> = row.get(0)?;
            let p256dh: Option<String> = row.get(1)?;
            let auth: Option<String> = row.get(2)?;
            let origin: Option<String> = row.get(3)?;
            let kinds: Option<BTreeMap<String, bool>> = json::get_optional(row, 4)?;
            let last_error: Option<String> = row.get(5)?;
            Ok(match (endpoint, p256dh, auth) {
                (Some(endpoint), Some(p256dh), Some(auth)) => Some(PushSubscription {
                    endpoint,
                    p256dh,
                    auth,
                    origin,
                    kinds,
                    last_error,
                }),
                _ => None,
            })
        })
        .optional()?;
    Ok(row.flatten())
}

fn parse_text<T>(row: &Row<'_>, column: usize) -> rusqlite::Result<T>
where
    T: std::str::FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    let text = row.get_ref(column)?.as_str()?;
    text.parse().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(column, Type::Text, Box::new(error))
    })
}
