//! Paired Devices, pairing-code minting and revocation, pairing-link host resolution, and
//! throttled `last_seen` / `last_route` updates.
//!
//! Pairing codes are stored in SQLite only as SHA-256 hashes. To keep plaintext codes and pairing
//! links out of SQLite's `dedupe` table (and its WAL and backups), `pair_mint` deduplication lives
//! only in memory for the code's lifetime and is evicted on use, revocation, or expiry.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use stead_protocol::pairing::{PAIRING_CODE_LIFETIME, PairingCode, PairingCodeRef, PairingLink};
use stead_protocol::request::{ErrorCode, Outcome, RequestError, ResponseBody};
use stead_protocol::server::{
    DedupeKey, NewDevice, Principal, RecordedResponse, RegisteredDevice, StoredPairingCode,
};
use stead_protocol::{Timestamp, Ulid};
use tungstenite::http::Uri;

use crate::database::devices::{self as db_devices, LAST_SEEN_THROTTLE, RevokeResult};
use crate::database::pairing_codes as db_codes;
use crate::database::{Changes, Database, MintedPairingCode, dedupe};
use crate::random;

/// How many times `pair_mint` retries if the 40-bit CSPRNG code collides with an existing hash.
const MAX_MINT_RETRIES: usize = 4;

/// Shared runtime state for paired Devices and pairing codes across all open sessions.
#[derive(Default)]
pub struct Devices {
    /// In-memory dedupe cache for `pair_mint`, keyed by `DedupeKey`. Evicted in strict commit
    /// order via [`on_commit`](Self::on_commit) and lazily on expiry.
    mint_cache: Mutex<HashMap<DedupeKey, CachedMint>>,
    /// Most recent recorded `last_seen_at` per active Device, used to skip redundant SQLite writes
    /// within [`LAST_SEEN_THROTTLE`].
    last_seen: Mutex<HashMap<Ulid, Timestamp>>,
}

struct CachedMint {
    code_id: Ulid,
    minted_by: Option<Ulid>,
    expires_at: Timestamp,
    recorded_at: Timestamp,
    outcome: Outcome,
}

impl Devices {
    /// Applies committed Device and pairing-code changes in strict commit order.
    ///
    /// Called from [`Database::open`]'s `on_commit` hook on the writer thread; never blocks on I/O
    /// or touches the database.
    pub fn on_commit(&self, changes: &Changes) {
        if !changes.minted_pairing_codes.is_empty()
            || !changes.invalidated_pairing_codes.is_empty()
            || !changes.revoked_devices.is_empty()
        {
            let mut cache = lock(&self.mint_cache);
            for minted in &changes.minted_pairing_codes {
                cache.insert(
                    minted.key,
                    CachedMint {
                        code_id: minted.code_id,
                        minted_by: minted.minted_by,
                        expires_at: minted.expires_at,
                        recorded_at: minted.recorded_at,
                        outcome: minted.outcome.clone(),
                    },
                );
            }
            for &code_id in &changes.invalidated_pairing_codes {
                cache.retain(|_, entry| entry.code_id != code_id);
            }
            for &device_id in &changes.revoked_devices {
                cache.retain(|key, entry| {
                    entry.minted_by != Some(device_id)
                        && key.principal != Principal::Device(device_id)
                });
            }
        }
        if !changes.revoked_devices.is_empty() {
            let mut last_seen = lock(&self.last_seen);
            for &device_id in &changes.revoked_devices {
                last_seen.remove(&device_id);
            }
        }
    }

    /// Returns a cached `pair_mint` outcome if `key` was minted recently and its code has not
    /// expired, been used, or been revoked.
    pub fn recorded_pair_mint(&self, key: &DedupeKey, now: Timestamp) -> Option<RecordedResponse> {
        let mut cache = lock(&self.mint_cache);
        cache.retain(|_, entry| now < entry.expires_at);
        cache.get(key).map(|entry| RecordedResponse {
            recorded_at: entry.recorded_at,
            outcome: entry.outcome.clone(),
        })
    }

    /// Looks up `device_id` for handshake auth or revocation checks, seeding the local `last_seen`
    /// throttle cache from SQLite.
    pub fn device(
        &self,
        database: &Database,
        device_id: Ulid,
    ) -> rusqlite::Result<Option<RegisteredDevice>> {
        let found = database.read(|connection| db_devices::auth(connection, device_id))?;
        if let Some(auth) = found
            && !auth.registered.revoked
            && let Some(last_seen_at) = auth.last_seen_at
        {
            self.note_loaded(device_id, last_seen_at);
        }
        Ok(found.map(|auth| auth.registered))
    }

    /// Notes that `device_id` was seen at `now` over `route`, writing to SQLite at most once per
    /// [`LAST_SEEN_THROTTLE`] per Device.
    pub fn note_seen(
        &self,
        database: &Database,
        device_id: Ulid,
        now: Timestamp,
        route: Option<&str>,
    ) -> rusqlite::Result<()> {
        if let Some(&previous) = lock(&self.last_seen).get(&device_id)
            && !throttle_elapsed(previous, now)
        {
            return Ok(());
        }
        let route = route.map(str::to_owned);
        let recorded = database
            .write(move |tx| db_devices::touch_last_seen(tx, device_id, now, route.as_deref()))?;
        let mut last_seen = lock(&self.last_seen);
        match recorded {
            Some(timestamp) => {
                last_seen
                    .entry(device_id)
                    .and_modify(|existing| {
                        if timestamp.unix_millis() > existing.unix_millis() {
                            *existing = timestamp;
                        }
                    })
                    .or_insert(timestamp);
            }
            None => {
                last_seen.remove(&device_id);
            }
        }
        Ok(())
    }

    /// Looks up a pairing code for [`Auth::Pair`](stead_protocol::handshake::Auth::Pair).
    pub fn pairing_code(
        &self,
        database: &Database,
        code: &PairingCode,
    ) -> rusqlite::Result<Option<StoredPairingCode>> {
        database.read(|connection| db_codes::lookup(connection, code))
    }

    /// Records a wrong pairing attempt against `code`.
    pub fn record_wrong_pairing_attempt(
        &self,
        database: &Database,
        code: &PairingCode,
    ) -> rusqlite::Result<()> {
        let code = code.clone();
        database.write(move |tx| db_codes::record_wrong_attempt(tx, &code))
    }

    /// Consumes `code` and registers `device` in one SQLite transaction.
    pub fn pair_device(
        &self,
        database: &Database,
        code: &PairingCode,
        device: NewDevice,
        last_route: Option<String>,
        now: Timestamp,
    ) -> rusqlite::Result<Option<Ulid>> {
        let device_id = random::ulid(now)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let code = code.clone();
        let paired = database.write(move |tx| {
            db_codes::consume_and_register(
                tx,
                &code,
                device_id,
                &device,
                last_route.as_deref(),
                now,
            )
        })?;
        if let Some(id) = paired {
            self.note_loaded(id, now);
        }
        Ok(paired)
    }

    /// Answers `devices_list` from a consistent read snapshot, refusing a revoked Device caller.
    pub fn list(
        &self,
        database: &Database,
        principal: Principal,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        database.read(|connection| {
            if let Principal::Device(caller) = principal
                && !db_devices::is_active(connection, caller)?
            {
                return Ok(device_revoked_error());
            }
            let devices = db_devices::list_active(connection)?;
            let pairing_codes = db_codes::list_outstanding(connection, now)?;
            Ok(Outcome::Result(ResponseBody::DevicesList {
                devices,
                pairing_codes,
            }))
        })
    }

    /// Answers `pair_mint`, storing only the hashed code in SQLite and keeping the dedupe outcome
    /// in memory for the code's lifetime.
    pub fn mint(
        self: &Arc<Self>,
        database: &Database,
        key: DedupeKey,
        public_url: Option<String>,
        ws_host: Option<String>,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        let environment_id = database.environment_id();
        let lifetime_ms =
            i64::try_from(PAIRING_CODE_LIFETIME.as_millis()).expect("5 minutes fit in i64");
        let expires_at = now
            .unix_millis()
            .checked_add(lifetime_ms)
            .and_then(Timestamp::from_unix_millis)
            .ok_or(rusqlite::Error::IntegralValueOutOfRange(
                0,
                now.unix_millis(),
            ))?;
        let minted_by = match key.principal {
            Principal::Local => None,
            Principal::Device(id) => Some(id),
        };
        let this = Arc::clone(self);
        database.write(move |tx| {
            if let Some(caller) = minted_by
                && !db_devices::is_active(tx, caller)?
            {
                return Ok(device_revoked_error());
            }
            if let Some(recorded) = this.recorded_pair_mint(&key, now) {
                return Ok(recorded.outcome);
            }
            let (code_id, code) = insert_fresh_code(tx, now, expires_at, minted_by)?;
            let link = resolve_pairing_link(
                public_url.as_deref(),
                ws_host.as_deref(),
                environment_id,
                &code,
            );
            let outcome = Outcome::Result(ResponseBody::PairMinted {
                code_id,
                code,
                expires_at,
                environment_id,
                link: link.map(Box::new),
            });
            tx.pairing_code_minted(MintedPairingCode {
                key,
                code_id,
                minted_by,
                expires_at,
                recorded_at: now,
                outcome: outcome.clone(),
            });
            Ok(outcome)
        })
    }

    /// Answers `device_revoke`, checking inside the transaction that the caller isn't a revoked
    /// Device.
    pub fn revoke_device(
        &self,
        database: &Database,
        key: DedupeKey,
        device_id: Ulid,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        database.write(move |tx| {
            if let Principal::Device(caller) = key.principal
                && !db_devices::is_active(tx, caller)?
            {
                return Ok(device_revoked_error());
            }
            dedupe::once(tx, &key, now, |tx| {
                match db_devices::revoke(tx, device_id, now)? {
                    RevokeResult::Revoked | RevokeResult::AlreadyRevoked => {
                        Ok(Outcome::Result(ResponseBody::DeviceRevoked))
                    }
                    RevokeResult::Unknown => Ok(Outcome::Error(RequestError::new(
                        ErrorCode::UnknownDevice,
                        "there is no such Device",
                    ))),
                }
            })
        })
    }

    /// Answers `pair_code_revoke`, checking inside the transaction that the caller isn't a revoked
    /// Device.
    pub fn revoke_pairing_code(
        &self,
        database: &Database,
        key: DedupeKey,
        pairing_code: PairingCodeRef,
        now: Timestamp,
    ) -> rusqlite::Result<Outcome> {
        database.write(move |tx| {
            if let Principal::Device(caller) = key.principal
                && !db_devices::is_active(tx, caller)?
            {
                return Ok(device_revoked_error());
            }
            dedupe::once(tx, &key, now, |tx| {
                if db_codes::revoke(tx, &pairing_code, now)? {
                    Ok(Outcome::Result(ResponseBody::PairCodeRevoked))
                } else {
                    Ok(Outcome::Error(RequestError::new(
                        ErrorCode::UnknownPairingCode,
                        "no such pairing code is outstanding",
                    )))
                }
            })
        })
    }

    fn note_loaded(&self, device_id: Ulid, timestamp: Timestamp) {
        lock(&self.last_seen)
            .entry(device_id)
            .and_modify(|existing| {
                if timestamp.unix_millis() > existing.unix_millis() {
                    *existing = timestamp;
                }
            })
            .or_insert(timestamp);
    }
}

/// Inserts a fresh random pairing code, retrying on the 1-in-2^40 hash collision.
fn insert_fresh_code(
    tx: &crate::database::WriteTx<'_>,
    now: Timestamp,
    expires_at: Timestamp,
    minted_by: Option<Ulid>,
) -> rusqlite::Result<(Ulid, PairingCode)> {
    let mut last_error = None;
    for _ in 0..MAX_MINT_RETRIES {
        let code_id = random::ulid(now)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let code = random::pairing_code()
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        match db_codes::insert(tx, code_id, &code, now, expires_at, minted_by) {
            Ok(()) => return Ok((code_id, code)),
            Err(rusqlite::Error::SqliteFailure(err, msg))
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                last_error = Some(rusqlite::Error::SqliteFailure(err, msg));
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.expect("at least one attempt ran"))
}

/// Builds a [`PairingLink`] from `listen.public_url`'s host and port, falling back to the `/ws`
/// request's `Host` header, or `None` when neither yields a valid route host.
pub fn resolve_pairing_link(
    public_url: Option<&str>,
    ws_host: Option<&str>,
    environment_id: Ulid,
    code: &PairingCode,
) -> Option<PairingLink> {
    if let Some(host) = public_url.and_then(route_host_from_public_url)
        && let Ok(link) = PairingLink::new(&host, environment_id, code.clone())
    {
        return Some(link);
    }
    ws_host.and_then(|host| {
        let host = host.trim().to_ascii_lowercase();
        PairingLink::new(&host, environment_id, code.clone()).ok()
    })
}

/// Extracts `host` or `host:port` from a `listen.public_url` (`http://` or `https://`), or `None`
/// if the URL is empty, malformed, uses another scheme, or carries userinfo.
pub fn route_host_from_public_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let uri: Uri = url.parse().ok()?;
    let scheme = uri.scheme_str()?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let authority = uri.authority()?;
    if authority.as_str().contains('@') || authority.as_str().ends_with(':') {
        return None;
    }
    let host = authority.host();
    if host.is_empty() {
        return None;
    }
    let host = host.to_ascii_lowercase();
    match authority.port_u16() {
        Some(port) => Some(format!("{host}:{port}")),
        None => Some(host),
    }
}

fn throttle_elapsed(previous: Timestamp, now: Timestamp) -> bool {
    let elapsed = i128::from(now.unix_millis()) - i128::from(previous.unix_millis());
    elapsed >= LAST_SEEN_THROTTLE.as_millis() as i128
}

fn device_revoked_error() -> Outcome {
    Outcome::Error(RequestError::new(
        ErrorCode::DeviceRevoked,
        "this Device has been revoked",
    ))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENV_ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
    const CODE: &str = "7K3M9QXZ";

    fn env_id() -> Ulid {
        ENV_ID.parse().unwrap()
    }

    fn code() -> PairingCode {
        CODE.parse().unwrap()
    }

    #[test]
    fn public_url_reduces_to_host_and_optional_port() {
        for (url, expected) in [
            ("https://steady.example.com", "steady.example.com"),
            ("https://steady.example.com/", "steady.example.com"),
            ("https://Steady.Example.COM/app?x=1", "steady.example.com"),
            ("https://steady.example.com:443", "steady.example.com:443"),
            (
                "https://steady.example.com:8443/",
                "steady.example.com:8443",
            ),
            ("http://100.64.0.7:7333", "100.64.0.7:7333"),
            ("https://[fd7a:115c:a1e0::1]", "[fd7a:115c:a1e0::1]"),
            (
                "https://[FD7A:115C:A1E0::1]:8443/",
                "[fd7a:115c:a1e0::1]:8443",
            ),
        ] {
            assert_eq!(
                route_host_from_public_url(url).as_deref(),
                Some(expected),
                "{url}"
            );
        }
        for bad in [
            "",
            "   ",
            "steady.example.com",
            "ftp://steady.example.com",
            "wss://steady.example.com",
            "https://user:pass@steady.example.com",
            "https://steady.example.com:",
            "https://",
            "not a url",
        ] {
            assert_eq!(route_host_from_public_url(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn resolve_pairing_link_prefers_public_url_then_ws_host_then_none() {
        let link = |public_url, ws_host| {
            resolve_pairing_link(public_url, ws_host, env_id(), &code())
                .map(|link| link.to_string())
        };
        assert_eq!(
            link(
                Some("https://steady.example.com:8443/"),
                Some("127.0.0.1:7333"),
            ),
            Some(format!(
                "https://steady.example.com:8443/pair#env={ENV_ID}&code={CODE}"
            ))
        );
        // Default port 443 is omitted in the pairing link.
        assert_eq!(
            link(Some("https://steady.example.com:443"), None),
            Some(format!(
                "https://steady.example.com/pair#env={ENV_ID}&code={CODE}"
            ))
        );
        // Without public_url, falls back to the `/ws` Host header (preserving non-default port).
        assert_eq!(
            link(None, Some("Steady.Tailnet:8443")),
            Some(format!(
                "https://steady.tailnet:8443/pair#env={ENV_ID}&code={CODE}"
            ))
        );
        // Invalid public_url falls back to `/ws` Host, or None without one.
        assert_eq!(
            link(Some("not a url"), Some("steady.example.com:9443")),
            Some(format!(
                "https://steady.example.com:9443/pair#env={ENV_ID}&code={CODE}"
            ))
        );
        assert_eq!(link(Some("https://steady.example.com:0"), None), None);
        assert_eq!(link(None, None), None);
        assert_eq!(link(None, Some("bad host/path")), None);
    }

    #[test]
    fn revoked_device_caller_is_refused_inside_every_device_transaction() {
        use stead_protocol::handshake::{ClientKind, Ed25519SigningKey};
        use stead_protocol::pairing::DeviceRole;

        let dir = tempfile::tempdir().unwrap();
        let now = Timestamp::from_unix_millis(1_700_000_000_000).unwrap();
        let devices = Arc::new(Devices::default());
        let on_commit_devices = Arc::clone(&devices);
        let database = Database::open(
            &dir.path().join("steady.db"),
            &dir.path().join("progress"),
            crate::database::MIGRATIONS,
            now,
            move |changes| on_commit_devices.on_commit(changes),
        )
        .unwrap();

        let key = |tail: u16, principal: Principal| DedupeKey {
            principal,
            client_request_id: format!("017f22e2-79b0-7cc3-98c4-dc0c0c07{tail:04x}")
                .parse()
                .unwrap(),
        };

        // Mint and pair two Devices, plus one outstanding code.
        let Outcome::Result(ResponseBody::PairMinted { code: c1, .. }) = devices
            .mint(&database, key(1, Principal::Local), None, None, now)
            .unwrap()
        else {
            panic!("mint 1");
        };
        let Outcome::Result(ResponseBody::PairMinted { code: c2, .. }) = devices
            .mint(&database, key(2, Principal::Local), None, None, now)
            .unwrap()
        else {
            panic!("mint 2");
        };
        let Outcome::Result(ResponseBody::PairMinted {
            code_id: outstanding_id,
            ..
        }) = devices
            .mint(&database, key(3, Principal::Local), None, None, now)
            .unwrap()
        else {
            panic!("mint 3");
        };
        let d1 = devices
            .pair_device(
                &database,
                &c1,
                NewDevice {
                    name: "d1".parse().unwrap(),
                    client_kind: ClientKind::Stead,
                    role: DeviceRole::Full,
                    public_key: Ed25519SigningKey::from_seed([1; 32]).public_key(),
                },
                None,
                now,
            )
            .unwrap()
            .unwrap();
        let d2 = devices
            .pair_device(
                &database,
                &c2,
                NewDevice {
                    name: "d2".parse().unwrap(),
                    client_kind: ClientKind::Stead,
                    role: DeviceRole::Full,
                    public_key: Ed25519SigningKey::from_seed([2; 32]).public_key(),
                },
                None,
                now,
            )
            .unwrap()
            .unwrap();

        // Revoke d1.
        assert_eq!(
            devices
                .revoke_device(&database, key(4, Principal::Local), d1, now)
                .unwrap(),
            Outcome::Result(ResponseBody::DeviceRevoked)
        );

        // Even if d1's request raced past ServerSession's pre-check, every handler refuses it
        // inside its own transaction and mutates nothing.
        let as_d1 = Principal::Device(d1);
        for outcome in [
            devices
                .mint(&database, key(5, as_d1), None, None, now)
                .unwrap(),
            devices.list(&database, as_d1, now).unwrap(),
            devices
                .revoke_device(&database, key(6, as_d1), d2, now)
                .unwrap(),
            devices
                .revoke_pairing_code(
                    &database,
                    key(7, as_d1),
                    PairingCodeRef::Id { id: outstanding_id },
                    now,
                )
                .unwrap(),
        ] {
            assert!(
                matches!(outcome, Outcome::Error(ref err) if err.code == ErrorCode::DeviceRevoked),
                "expected DeviceRevoked, got {outcome:?}"
            );
        }

        // Neither d2 nor the outstanding pairing code was touched, and no new code was minted.
        let Outcome::Result(ResponseBody::DevicesList {
            devices: active,
            pairing_codes,
        }) = devices.list(&database, Principal::Local, now).unwrap()
        else {
            panic!("expected DevicesList");
        };
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, d2);
        assert_eq!(pairing_codes.len(), 1);
        assert_eq!(pairing_codes[0].id, outstanding_id);
    }
}
