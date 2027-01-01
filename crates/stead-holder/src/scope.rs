//! Places a detached holder into a transient systemd user scope on Linux
//! (`stead-holder-<id>.scope` in `stead.slice`, with no `PartOf=`), falling back to `setsid`
//! elsewhere or when a scope cannot be created (ADR 0007).

use serde::{Deserialize, Serialize};

use crate::paths::HolderId;

/// The systemd user slice that holds every Stead holder scope on Linux.
pub const SLICE: &str = "stead.slice";

/// The transient systemd scope unit name for `id`: `stead-holder-<id>.scope`.
pub fn unit_name(id: &HolderId) -> String {
    format!("stead-holder-{id}.scope")
}

/// How a detached holder was placed outside Steady's lifecycle.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HolderPlacement {
    /// Placed into its own transient systemd user scope in [`SLICE`] with no `PartOf=`.
    SystemdScope {
        /// The transient scope unit name (`stead-holder-<id>.scope`).
        unit: String,
        /// The slice containing the scope (`stead.slice`).
        slice: String,
    },
    /// Detached via double-fork and `setsid`.
    #[default]
    Setsid,
}

/// The placement outcome and any fallback warning produced while isolating a holder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlacementOutcome {
    pub placement: HolderPlacement,
    pub warning: Option<String>,
}

fn setsid_fallback(id: &HolderId, reason: impl std::fmt::Display) -> PlacementOutcome {
    PlacementOutcome {
        placement: HolderPlacement::Setsid,
        warning: Some(format!(
            "cannot place holder {id} in {}: {reason}; falling back to setsid",
            unit_name(id)
        )),
    }
}

/// Places `pid` into `stead-holder-<id>.scope` in [`SLICE`] when a Linux systemd user manager
/// is available, otherwise returns [`HolderPlacement::Setsid`] with a warning explaining why.
pub(crate) fn place(id: &HolderId, pid: u32) -> PlacementOutcome {
    #[cfg(target_os = "linux")]
    {
        let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from);
        linux::place_in_runtime_dir(runtime_dir.as_deref(), id, pid, linux::SCOPE_TIMEOUT)
    }

    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        setsid_fallback(id, "systemd user scopes are only available on Linux")
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::future::Future;
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::pin::{Pin, pin};
    use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
    use std::task::{Context, Poll, Waker};
    use std::thread;
    use std::time::Duration;

    use futures_util::future::{Either, select};
    use futures_util::stream::StreamExt;
    use zbus::connection::Builder;
    use zbus::message::Type;
    use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath, Variant};

    use super::{HolderPlacement, PlacementOutcome, SLICE, setsid_fallback, unit_name};
    use crate::paths::HolderId;

    const SYSTEMD_SERVICE: &str = "org.freedesktop.systemd1";
    const SYSTEMD_PATH: &str = "/org/freedesktop/systemd1";
    const SYSTEMD_MANAGER: &str = "org.freedesktop.systemd1.Manager";
    /// Maximum D-Bus v1 message length permitted by the specification (128 MiB).
    const MAX_DBUS_MESSAGE_LEN: usize = 128 * 1024 * 1024;
    const FIELD_CODE_SENDER: u8 = 7;
    /// Unknown D-Bus header field code ignored per the D-Bus specification (and `zbus`).
    const FIELD_CODE_IGNORED: u8 = 255;

    /// Bounds the entire D-Bus scope placement exchange so a wedged user manager never stalls
    /// holder startup.
    pub(super) const SCOPE_TIMEOUT: Duration = Duration::from_secs(5);

    enum PlaceError {
        /// Could not reach `org.freedesktop.systemd1` on this connection; try another transport.
        Unavailable(String),
        /// Reached systemd, which rejected the unit or failed the transient scope job.
        Failed(String),
    }

    impl PlaceError {
        fn into_message(self) -> String {
            match self {
                Self::Unavailable(msg) | Self::Failed(msg) => msg,
            }
        }
    }

    pub(super) fn place_in_runtime_dir(
        runtime_dir: Option<&Path>,
        id: &HolderId,
        pid: u32,
        timeout: Duration,
    ) -> PlacementOutcome {
        let Some(runtime_dir) = runtime_dir.filter(|dir| !dir.as_os_str().is_empty()) else {
            return setsid_fallback(
                id,
                "no systemd user manager is available (XDG_RUNTIME_DIR is not set)",
            );
        };
        let private_path = runtime_dir.join("systemd/private");
        if !private_path.exists() {
            return setsid_fallback(
                id,
                format!(
                    "no systemd user manager is available ({} does not exist)",
                    private_path.display()
                ),
            );
        }
        let bus_path = runtime_dir.join("bus");

        let result = zbus::block_on(with_timeout(
            timeout,
            place_via_systemd(&private_path, &bus_path, id, pid, timeout),
        ));
        match result {
            Ok(Ok(unit)) => PlacementOutcome {
                placement: HolderPlacement::SystemdScope {
                    unit,
                    slice: SLICE.to_owned(),
                },
                warning: None,
            },
            Ok(Err(reason)) => setsid_fallback(id, reason),
            Err(()) => setsid_fallback(
                id,
                format!(
                    "timed out after {}ms waiting for systemd scope {}",
                    timeout.as_millis(),
                    unit_name(id)
                ),
            ),
        }
    }

    async fn place_via_systemd(
        private_path: &Path,
        bus_path: &Path,
        id: &HolderId,
        pid: u32,
        timeout: Duration,
    ) -> Result<String, String> {
        // Prefer the user's brokered session bus (`$XDG_RUNTIME_DIR/bus`) when present: the bus
        // stamps unique sender names (`:1.x`) on systemd's replies and needs no p2p socket shim.
        let mut bus_err = None;
        if bus_path.exists() {
            match connect_session_bus(bus_path, timeout).await {
                Ok(conn) => match place_on_connection(&conn, id, pid).await {
                    Ok(unit) => return Ok(unit),
                    Err(PlaceError::Failed(reason)) => return Err(reason),
                    Err(PlaceError::Unavailable(reason)) => bus_err = Some(reason),
                },
                Err(reason) => bus_err = Some(reason),
            }
        }

        // Fall back to systemd's direct private socket (`$XDG_RUNTIME_DIR/systemd/private`) for
        // headless machines without a user session bus (or when the bus cannot reach systemd).
        match connect_private_socket(private_path, timeout).await {
            Ok((conn, _bridge)) => place_on_connection(&conn, id, pid)
                .await
                .map_err(PlaceError::into_message),
            Err(private_err) => Err(match bus_err {
                Some(bus_err) => format!("{bus_err}; {private_err}"),
                None => private_err,
            }),
        }
    }

    async fn connect_session_bus(bus_path: &Path, timeout: Duration) -> Result<Connection, String> {
        let stream = UnixStream::connect(bus_path)
            .map_err(|err| format!("cannot connect to {}: {err}", bus_path.display()))?;
        Builder::unix_stream(stream)
            .method_timeout(timeout)
            .build()
            .await
            .map_err(|err| format!("D-Bus handshake on {} failed: {err}", bus_path.display()))
    }

    async fn connect_private_socket(
        private_path: &Path,
        timeout: Duration,
    ) -> Result<(Connection, PrivateBridge), String> {
        let real_stream = UnixStream::connect(private_path)
            .map_err(|err| format!("cannot connect to {}: {err}", private_path.display()))?;
        let (zbus_stream, bridge) = PrivateBridge::start(real_stream)
            .map_err(|err| format!("cannot bridge {}: {err}", private_path.display()))?;
        let conn = Builder::unix_stream(zbus_stream)
            .p2p()
            .method_timeout(timeout)
            .build()
            .await
            .map_err(|err| {
                format!(
                    "D-Bus handshake on {} failed: {err}",
                    private_path.display()
                )
            })?;
        Ok((conn, bridge))
    }

    async fn place_on_connection(
        conn: &Connection,
        id: &HolderId,
        pid: u32,
    ) -> Result<String, PlaceError> {
        let dest = conn.is_bus().then_some(SYSTEMD_SERVICE);

        // Register the JobRemoved match rule before calling StartTransientUnit so a fast
        // completion cannot arrive before the stream is listening.
        let mut rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .path(SYSTEMD_PATH)
            .interface(SYSTEMD_MANAGER)
            .member("JobRemoved");
        if conn.is_bus() {
            rule = rule.sender(SYSTEMD_SERVICE);
        }
        let rule = rule.build().map_err(|err| {
            PlaceError::Unavailable(format!("invalid JobRemoved match rule: {err}"))
        })?;
        let mut job_removed = MessageStream::for_match_rule(rule, conn, None)
            .await
            .map_err(|err| {
                PlaceError::Unavailable(format!("cannot watch JobRemoved signals: {err}"))
            })?;

        conn.call_method(dest, SYSTEMD_PATH, Some(SYSTEMD_MANAGER), "Subscribe", &())
            .await
            .map_err(|err| PlaceError::Unavailable(format!("systemd Subscribe failed: {err}")))?;

        let unit = unit_name(id);
        let description = format!("Stead holder {id}");
        let pids = vec![pid];
        // Intentionally omit `PartOf` so restarting or stopping Steady never touches holders.
        let properties: Vec<(&str, Variant<'_>)> = vec![
            ("Description", Variant::from(description.as_str())),
            ("Slice", Variant::from(SLICE)),
            ("PIDs", Variant::from(pids)),
            ("CollectMode", Variant::from("inactive-or-failed")),
        ];
        let aux: Vec<(&str, Vec<(&str, Variant<'_>)>)> = Vec::new();

        let reply = conn
            .call_method(
                dest,
                SYSTEMD_PATH,
                Some(SYSTEMD_MANAGER),
                "StartTransientUnit",
                &(unit.as_str(), "fail", properties, aux),
            )
            .await
            .map_err(|err| {
                PlaceError::Failed(format!("StartTransientUnit({unit}) failed: {err}"))
            })?;
        let job_path: OwnedObjectPath = reply.body().deserialize().map_err(|err| {
            PlaceError::Failed(format!("invalid StartTransientUnit reply: {err}"))
        })?;

        while let Some(item) = job_removed.next().await {
            let msg = item.map_err(|err| {
                PlaceError::Failed(format!("error reading JobRemoved signal: {err}"))
            })?;
            let Ok((_job_id, removed_job, removed_unit, result)): Result<
                (u32, OwnedObjectPath, String, String),
                _,
            > = msg.body().deserialize() else {
                continue;
            };
            if removed_job == job_path && removed_unit == unit {
                if result == "done" {
                    return Ok(unit);
                }
                return Err(PlaceError::Failed(format!(
                    "systemd scope job for {unit} ended with {result:?}"
                )));
            }
        }

        Err(PlaceError::Failed(format!(
            "D-Bus connection closed before JobRemoved for {unit}"
        )))
    }

    enum SaslEvent {
        ExpectReply,
        Begin,
    }

    /// Bridges `zbus` to systemd's direct peer-to-peer socket (`$XDG_RUNTIME_DIR/systemd/private`).
    ///
    /// Systemd's `sd-bus` configures `sd_bus_set_sender("org.freedesktop.systemd1")` on its
    /// private socket, stamping a well-known name in `FieldCode::Sender`, whereas `zbus` requires
    /// every `Sender` header field to parse as a `UniqueName` (`:1.x` or `org.freedesktop.DBus`).
    /// This bridge forwards SASL unchanged and turns non-unique `Sender` fields on incoming p2p
    /// messages into ignored unknown fields (`255`) in place.
    struct PrivateBridge {
        real: UnixStream,
        bridge: UnixStream,
        c2s: Option<thread::JoinHandle<()>>,
        s2c: Option<thread::JoinHandle<()>>,
    }

    impl PrivateBridge {
        fn start(real: UnixStream) -> io::Result<(UnixStream, Self)> {
            let (zbus_stream, bridge_stream) = UnixStream::pair()?;
            let real_read = real.try_clone()?;
            let real_write = real.try_clone()?;
            let bridge_read = bridge_stream.try_clone()?;
            let bridge_write = bridge_stream.try_clone()?;
            let (sasl_tx, sasl_rx) = mpsc::channel();

            let c2s = thread::Builder::new()
                .name("holder-scope-c2s".to_owned())
                .spawn(move || run_c2s(bridge_read, real_write, sasl_tx))?;
            let s2c = thread::Builder::new()
                .name("holder-scope-s2c".to_owned())
                .spawn(move || run_s2c(real_read, bridge_write, sasl_rx))?;

            Ok((
                zbus_stream,
                Self {
                    real,
                    bridge: bridge_stream,
                    c2s: Some(c2s),
                    s2c: Some(s2c),
                },
            ))
        }
    }

    impl Drop for PrivateBridge {
        fn drop(&mut self) {
            let _ = self.real.shutdown(Shutdown::Both);
            let _ = self.bridge.shutdown(Shutdown::Both);
            if let Some(handle) = self.c2s.take() {
                let _ = handle.join();
            }
            if let Some(handle) = self.s2c.take() {
                let _ = handle.join();
            }
        }
    }

    fn run_c2s(
        mut bridge_read: UnixStream,
        mut real_write: UnixStream,
        sasl_tx: mpsc::Sender<SaslEvent>,
    ) {
        let mut chunk = [0_u8; 4096];
        let mut pending = Vec::new();
        let mut saw_nul = false;

        loop {
            let Ok(n) = bridge_read.read(&mut chunk) else {
                return;
            };
            if n == 0 {
                return;
            }
            pending.extend_from_slice(&chunk[..n]);

            let mut scan = 0usize;
            if !saw_nul {
                if pending.is_empty() {
                    continue;
                }
                if pending[0] == 0 {
                    scan = 1;
                }
                saw_nul = true;
            }

            let mut began = false;
            while let Some(rel_end) = pending[scan..].windows(2).position(|w| w == b"\r\n") {
                let line = &pending[scan..scan + rel_end];
                scan += rel_end + 2;
                if line == b"BEGIN" {
                    let _ = sasl_tx.send(SaslEvent::Begin);
                    began = true;
                    break;
                }
                let _ = sasl_tx.send(SaslEvent::ExpectReply);
            }

            if began {
                if real_write.write_all(&pending).is_err() {
                    return;
                }
                pending.clear();
                drop(sasl_tx);
                let _ = io::copy(&mut bridge_read, &mut real_write);
                let _ = real_write.shutdown(Shutdown::Write);
                return;
            }

            if scan > 0 {
                if real_write.write_all(&pending[..scan]).is_err() {
                    return;
                }
                pending.drain(..scan);
            }
        }
    }

    fn run_s2c(
        mut real_read: UnixStream,
        mut bridge_write: UnixStream,
        sasl_rx: mpsc::Receiver<SaslEvent>,
    ) {
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 4096];

        loop {
            match sasl_rx.recv() {
                Ok(SaslEvent::ExpectReply) => {
                    let line_end = loop {
                        if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                            break pos + 2;
                        }
                        let Ok(n) = real_read.read(&mut chunk) else {
                            return;
                        };
                        if n == 0 {
                            if !buf.is_empty() {
                                let _ = bridge_write.write_all(&buf);
                            }
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    };
                    let rest = buf.split_off(line_end);
                    if bridge_write.write_all(&buf).is_err() {
                        return;
                    }
                    buf = rest;
                }
                Ok(SaslEvent::Begin) => break,
                Err(_) => return,
            }
        }

        loop {
            while buf.len() < 16 {
                let Ok(n) = real_read.read(&mut chunk) else {
                    return;
                };
                if n == 0 {
                    if !buf.is_empty() {
                        let _ = bridge_write.write_all(&buf);
                    }
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
            }

            let Some(msg_len) = dbus_message_len(&buf[..16]) else {
                let _ = bridge_write.write_all(&buf);
                let _ = io::copy(&mut real_read, &mut bridge_write);
                return;
            };

            while buf.len() < msg_len {
                let Ok(n) = real_read.read(&mut chunk) else {
                    return;
                };
                if n == 0 {
                    let _ = bridge_write.write_all(&buf);
                    return;
                }
                buf.extend_from_slice(&chunk[..n]);
            }

            let rest = buf.split_off(msg_len);
            strip_non_unique_p2p_sender(&mut buf);
            if bridge_write.write_all(&buf).is_err() {
                return;
            }
            buf = rest;
        }
    }

    fn read_dbus_u32(little_endian: bool, bytes: &[u8]) -> Option<u32> {
        let arr: [u8; 4] = bytes.try_into().ok()?;
        Some(if little_endian {
            u32::from_le_bytes(arr)
        } else {
            u32::from_be_bytes(arr)
        })
    }

    pub(super) fn dbus_message_len(header: &[u8]) -> Option<usize> {
        if header.len() < 16 || header[3] != 1 {
            return None;
        }
        let le = match header[0] {
            b'l' => true,
            b'B' => false,
            _ => return None,
        };
        let body_len = usize::try_from(read_dbus_u32(le, &header[4..8])?).ok()?;
        let fields_len = usize::try_from(read_dbus_u32(le, &header[12..16])?).ok()?;
        let padded_fields = fields_len.checked_add(7)? & !7;
        let total = 16_usize.checked_add(padded_fields)?.checked_add(body_len)?;
        (total <= MAX_DBUS_MESSAGE_LEN).then_some(total)
    }

    /// Rewrites any well-known (non-unique) `FieldCode::Sender` header entry in a raw D-Bus v1
    /// message to an ignored unknown field code (`255`) in place without changing message layout.
    pub(super) fn strip_non_unique_p2p_sender(msg: &mut [u8]) {
        if msg.len() < 16 || msg[3] != 1 {
            return;
        }
        let le = match msg[0] {
            b'l' => true,
            b'B' => false,
            _ => return,
        };
        let Some(fields_len) =
            read_dbus_u32(le, &msg[12..16]).and_then(|n| usize::try_from(n).ok())
        else {
            return;
        };
        let Some(fields_end) = 16_usize.checked_add(fields_len) else {
            return;
        };
        let Some(fields) = msg.get_mut(16..fields_end) else {
            return;
        };

        let mut pos = 0usize;
        while pos < fields.len() {
            pos = (pos + 7) & !7;
            if pos >= fields.len() {
                break;
            }
            let field_start = pos;
            let code = fields[pos];
            pos += 1;

            let Some(&sig_len_byte) = fields.get(pos) else {
                break;
            };
            let sig_len = usize::from(sig_len_byte);
            pos += 1;
            let Some(sig_end) = pos.checked_add(sig_len) else {
                break;
            };
            if fields.get(sig_end) != Some(&0) {
                break;
            }
            let sig = &fields[pos..sig_end];
            let is_sender_str = code == FIELD_CODE_SENDER && sig == b"s";
            let sig_kind = match sig {
                b"s" | b"o" => b's',
                b"u" | b"i" | b"b" | b"h" => b'u',
                b"g" => b'g',
                b"y" => b'y',
                b"n" | b"q" => b'n',
                b"x" | b"t" | b"d" => b'x',
                _ => break,
            };
            pos = sig_end + 1;

            match sig_kind {
                b's' => {
                    pos = (pos + 3) & !3;
                    let Some(len_end) = pos.checked_add(4) else {
                        break;
                    };
                    let Some(len_slice) = fields.get(pos..len_end) else {
                        break;
                    };
                    let Some(str_len) =
                        read_dbus_u32(le, len_slice).and_then(|n| usize::try_from(n).ok())
                    else {
                        break;
                    };
                    pos = len_end;
                    let Some(str_end) = pos.checked_add(str_len) else {
                        break;
                    };
                    if fields.get(str_end) != Some(&0) {
                        break;
                    }
                    if is_sender_str {
                        let sender = &fields[pos..str_end];
                        if !sender.starts_with(b":") && sender != b"org.freedesktop.DBus" {
                            fields[field_start] = FIELD_CODE_IGNORED;
                        }
                    }
                    pos = str_end + 1;
                }
                b'u' => {
                    pos = (pos + 3) & !3;
                    let Some(next) = pos.checked_add(4) else {
                        break;
                    };
                    if next > fields.len() {
                        break;
                    }
                    pos = next;
                }
                b'g' => {
                    let Some(&g_len) = fields.get(pos) else {
                        break;
                    };
                    let Some(next) = pos
                        .checked_add(1)
                        .and_then(|p| p.checked_add(usize::from(g_len)))
                        .and_then(|p| p.checked_add(1))
                    else {
                        break;
                    };
                    if next > fields.len() {
                        break;
                    }
                    pos = next;
                }
                b'y' => {
                    let Some(next) = pos.checked_add(1) else {
                        break;
                    };
                    if next > fields.len() {
                        break;
                    }
                    pos = next;
                }
                b'n' => {
                    pos = (pos + 1) & !1;
                    let Some(next) = pos.checked_add(2) else {
                        break;
                    };
                    if next > fields.len() {
                        break;
                    }
                    pos = next;
                }
                b'x' => {
                    pos = (pos + 7) & !7;
                    let Some(next) = pos.checked_add(8) else {
                        break;
                    };
                    if next > fields.len() {
                        break;
                    }
                    pos = next;
                }
                _ => break,
            }
        }
    }

    async fn with_timeout<F: Future>(duration: Duration, future: F) -> Result<F::Output, ()> {
        let deadline = Deadline::new(duration);
        match select(pin!(future), deadline).await {
            Either::Left((value, deadline)) => {
                drop(deadline);
                Ok(value)
            }
            Either::Right(((), _)) => Err(()),
        }
    }

    struct DeadlineState {
        fired: bool,
        cancelled: bool,
        waker: Option<Waker>,
    }

    struct Deadline {
        state: Arc<(Mutex<DeadlineState>, Condvar)>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Deadline {
        fn new(duration: Duration) -> Self {
            let state = Arc::new((
                Mutex::new(DeadlineState {
                    fired: false,
                    cancelled: false,
                    waker: None,
                }),
                Condvar::new(),
            ));
            let thread_state = Arc::clone(&state);
            let handle = thread::Builder::new()
                .name("holder-scope-timeout".to_owned())
                .spawn(move || {
                    let (lock, cvar) = &*thread_state;
                    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    let (mut guard, _) = cvar
                        .wait_timeout_while(guard, duration, |state| !state.cancelled)
                        .unwrap_or_else(PoisonError::into_inner);
                    if !guard.cancelled {
                        guard.fired = true;
                        if let Some(waker) = guard.waker.take() {
                            drop(guard);
                            waker.wake();
                        }
                    }
                })
                .ok();
            Self { state, handle }
        }
    }

    impl Future for Deadline {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let (lock, _) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if guard.fired {
                Poll::Ready(())
            } else {
                guard.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    impl Drop for Deadline {
        fn drop(&mut self) {
            let (lock, cvar) = &*self.state;
            {
                let mut guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                guard.cancelled = true;
                cvar.notify_all();
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_unit_name_follows_contract() {
        let id = HolderId::new("h-01_abc").unwrap();
        assert_eq!(unit_name(&id), "stead-holder-h-01_abc.scope");
        assert_eq!(SLICE, "stead.slice");
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use std::collections::BTreeMap;
        use std::fs;
        use std::os::unix::net::UnixListener;
        use std::path::Path;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::thread;
        use std::time::Duration;

        use zbus::connection::Builder;
        use zbus::{Guid, OwnedObjectPath, OwnedVariant};

        use super::super::linux::{
            dbus_message_len, place_in_runtime_dir, strip_non_unique_p2p_sender,
        };
        use super::*;

        /// Recorded arguments of one `StartTransientUnit` call.
        #[derive(Debug)]
        struct TransientCall {
            subscribed_before_call: bool,
            name: String,
            mode: String,
            properties: BTreeMap<String, OwnedVariant>,
            aux_len: usize,
        }

        #[derive(Clone)]
        enum Mode {
            Succeed,
            Reject(String),
            JobFailed(String),
            Hang,
        }

        struct FakeSystemdManager {
            mode: Mode,
            subscribed: Arc<AtomicBool>,
            calls: Arc<Mutex<Vec<TransientCall>>>,
        }

        #[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
        impl FakeSystemdManager {
            fn subscribe(&self) {
                self.subscribed.store(true, Ordering::SeqCst);
            }

            async fn start_transient_unit(
                &self,
                #[zbus(connection)] conn: &zbus::Connection,
                name: String,
                mode: String,
                properties: Vec<(String, OwnedVariant)>,
                aux: Vec<(String, Vec<(String, OwnedVariant)>)>,
            ) -> zbus::fdo::Result<OwnedObjectPath> {
                let subscribed_before_call = self.subscribed.load(Ordering::SeqCst);
                self.calls.lock().unwrap().push(TransientCall {
                    subscribed_before_call,
                    name: name.clone(),
                    mode,
                    properties: properties.into_iter().collect(),
                    aux_len: aux.len(),
                });
                match &self.mode {
                    Mode::Reject(msg) => Err(zbus::fdo::Error::Failed(msg.clone())),
                    Mode::Hang => {
                        let job: OwnedObjectPath =
                            "/org/freedesktop/systemd1/job/42".try_into().unwrap();
                        Ok(job)
                    }
                    Mode::Succeed | Mode::JobFailed(_) => {
                        let result = match &self.mode {
                            Mode::Succeed => "done".to_owned(),
                            Mode::JobFailed(status) => status.clone(),
                            _ => unreachable!(),
                        };
                        let job: OwnedObjectPath =
                            "/org/freedesktop/systemd1/job/42".try_into().unwrap();
                        let unrelated_job: OwnedObjectPath =
                            "/org/freedesktop/systemd1/job/7".try_into().unwrap();
                        let conn = conn.clone();
                        let job_for_signal = job.clone();
                        thread::spawn(move || {
                            zbus::block_on(async move {
                                // Emit an unrelated JobRemoved first to ensure we filter by job+unit.
                                let _ = conn
                                    .emit_signal(
                                        None::<&str>,
                                        "/org/freedesktop/systemd1",
                                        "org.freedesktop.systemd1.Manager",
                                        "JobRemoved",
                                        &(7_u32, unrelated_job, "other.scope", "failed"),
                                    )
                                    .await;
                                let _ = conn
                                    .emit_signal(
                                        None::<&str>,
                                        "/org/freedesktop/systemd1",
                                        "org.freedesktop.systemd1.Manager",
                                        "JobRemoved",
                                        &(42_u32, job_for_signal, name, result),
                                    )
                                    .await;
                            });
                        });
                        Ok(job)
                    }
                }
            }
        }

        struct FakeUserManager {
            runtime_dir: std::path::PathBuf,
            calls: Arc<Mutex<Vec<TransientCall>>>,
            stop: Arc<AtomicBool>,
            streams: Arc<Mutex<Vec<std::os::unix::net::UnixStream>>>,
            thread: Option<thread::JoinHandle<()>>,
        }

        /// Appends a `SENDER = "org.freedesktop.systemd1"` header field to a raw D-Bus message,
        /// matching what systemd's `sd-bus` (`sd_bus_set_sender`) emits on `systemd/private`.
        fn inject_systemd_sender(msg: &[u8]) -> Vec<u8> {
            assert!(msg.len() >= 16);
            let le = msg[0] == b'l';
            let read_u32 = |bytes: &[u8]| -> u32 {
                let arr: [u8; 4] = bytes.try_into().unwrap();
                if le {
                    u32::from_le_bytes(arr)
                } else {
                    u32::from_be_bytes(arr)
                }
            };
            let write_u32 = |val: u32| -> [u8; 4] {
                if le {
                    val.to_le_bytes()
                } else {
                    val.to_be_bytes()
                }
            };
            let body_len = read_u32(&msg[4..8]) as usize;
            let fields_len = read_u32(&msg[12..16]) as usize;
            let orig_header_end = 16 + ((fields_len + 7) & !7);
            let body = &msg[orig_header_end..orig_header_end + body_len];

            let mut new_fields = msg[16..16 + fields_len].to_vec();
            while !new_fields.len().is_multiple_of(8) {
                new_fields.push(0);
            }
            let sender = b"org.freedesktop.systemd1";
            new_fields.push(7); // FieldCode::Sender
            new_fields.extend_from_slice(&[1, b's', 0]);
            new_fields.extend_from_slice(&write_u32(sender.len() as u32));
            new_fields.extend_from_slice(sender);
            new_fields.push(0);

            let new_fields_len = new_fields.len() as u32;
            while !new_fields.len().is_multiple_of(8) {
                new_fields.push(0);
            }

            let mut out = Vec::with_capacity(16 + new_fields.len() + body.len());
            out.extend_from_slice(&msg[..12]);
            out.extend_from_slice(&write_u32(new_fields_len));
            out.extend_from_slice(&new_fields);
            out.extend_from_slice(body);
            out
        }

        /// Wraps an accepted client socket so every D-Bus message sent by `FakeSystemdManager`
        /// gets `SENDER = "org.freedesktop.systemd1"` stamped onto its header, reproducing real
        /// `systemd --user`'s private socket wire behavior.
        fn wrap_with_systemd_sender(
            client: std::os::unix::net::UnixStream,
        ) -> (std::os::unix::net::UnixStream, [thread::JoinHandle<()>; 2]) {
            use std::io::{Read, Write};
            use std::os::unix::net::UnixStream;

            let (server_end, proxy_end) = UnixStream::pair().unwrap();
            let mut client_r = client.try_clone().unwrap();
            let mut proxy_w = proxy_end.try_clone().unwrap();
            let mut proxy_r = proxy_end;
            let mut client_w = client;

            // Client -> fake server: pass through verbatim.
            let c2s = thread::spawn(move || {
                let _ = std::io::copy(&mut client_r, &mut proxy_w);
                let _ = proxy_w.shutdown(std::net::Shutdown::Write);
            });

            // Fake server -> client: pass SASL lines through, then stamp SENDER on D-Bus frames.
            let s2c = thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0_u8; 4096];
                // Wait for the two SASL replies (`OK ...` and `AGREE_UNIX_FD`) sent for zbus.
                let mut lines_left = 2usize;
                while lines_left > 0 {
                    while let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                        let rest = buf.split_off(pos + 2);
                        if client_w.write_all(&buf).is_err() {
                            return;
                        }
                        buf = rest;
                        lines_left -= 1;
                        if lines_left == 0 {
                            break;
                        }
                    }
                    if lines_left == 0 {
                        break;
                    }
                    let Ok(n) = proxy_r.read(&mut chunk) else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }

                loop {
                    while buf.len() < 16 {
                        let Ok(n) = proxy_r.read(&mut chunk) else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let le = buf[0] == b'l';
                    let read_u32 = |bytes: &[u8]| -> u32 {
                        let arr: [u8; 4] = bytes.try_into().unwrap();
                        if le {
                            u32::from_le_bytes(arr)
                        } else {
                            u32::from_be_bytes(arr)
                        }
                    };
                    let body_len = read_u32(&buf[4..8]) as usize;
                    let fields_len = read_u32(&buf[12..16]) as usize;
                    let msg_len = 16 + ((fields_len + 7) & !7) + body_len;
                    while buf.len() < msg_len {
                        let Ok(n) = proxy_r.read(&mut chunk) else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let rest = buf.split_off(msg_len);
                    let patched = inject_systemd_sender(&buf);
                    if client_w.write_all(&patched).is_err() {
                        return;
                    }
                    buf = rest;
                }
            });

            (server_end, [c2s, s2c])
        }

        impl FakeUserManager {
            fn start(mode: Mode) -> Self {
                Self::start_with_options(mode, false)
            }

            fn start_with_systemd_sender(mode: Mode) -> Self {
                Self::start_with_options(mode, true)
            }

            fn start_with_options(mode: Mode, stamp_systemd_sender: bool) -> Self {
                static NEXT: AtomicUsize = AtomicUsize::new(0);
                let runtime_dir = std::env::temp_dir().join(format!(
                    "sh-scope-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                let _ = fs::remove_dir_all(&runtime_dir);
                let systemd_dir = runtime_dir.join("systemd");
                fs::create_dir_all(&systemd_dir).unwrap();
                let socket_path = systemd_dir.join("private");
                let listener = UnixListener::bind(&socket_path).unwrap();
                listener.set_nonblocking(true).unwrap();

                let calls = Arc::new(Mutex::new(Vec::new()));
                let stop = Arc::new(AtomicBool::new(false));
                let streams = Arc::new(Mutex::new(Vec::new()));
                let thread_calls = Arc::clone(&calls);
                let thread_stop = Arc::clone(&stop);
                let thread_streams = Arc::clone(&streams);
                let thread = thread::spawn(move || {
                    let mut conn_threads = Vec::new();
                    while !thread_stop.load(Ordering::SeqCst) {
                        match listener.accept() {
                            Ok((stream, _)) => {
                                let _ = stream.set_nonblocking(false);
                                if let Ok(handle) = stream.try_clone() {
                                    thread_streams.lock().unwrap().push(handle);
                                }
                                let server_stream = if stamp_systemd_sender {
                                    let (wrapped, proxy_threads) = wrap_with_systemd_sender(stream);
                                    conn_threads.extend(proxy_threads);
                                    if let Ok(handle) = wrapped.try_clone() {
                                        thread_streams.lock().unwrap().push(handle);
                                    }
                                    wrapped
                                } else {
                                    stream
                                };
                                let mode = mode.clone();
                                let calls = Arc::clone(&thread_calls);
                                let stop_conn = Arc::clone(&thread_stop);
                                conn_threads.push(thread::spawn(move || {
                                    let manager = FakeSystemdManager {
                                        mode,
                                        subscribed: Arc::new(AtomicBool::new(false)),
                                        calls,
                                    };
                                    zbus::block_on(async move {
                                        let Ok(conn) = Builder::unix_stream(server_stream)
                                            .server(Guid::generate())
                                            .p2p()
                                            .serve_at("/org/freedesktop/systemd1", manager)
                                            .build()
                                            .await
                                        else {
                                            return;
                                        };
                                        let mut incoming = zbus::MessageStream::from(&conn);
                                        while futures_util::stream::StreamExt::next(&mut incoming)
                                            .await
                                            .is_some()
                                            && !stop_conn.load(Ordering::SeqCst)
                                        {
                                        }
                                        drop(conn);
                                    });
                                }));
                            }
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                thread::sleep(Duration::from_millis(5));
                            }
                            Err(_) => break,
                        }
                    }
                    for handle in conn_threads {
                        let _ = handle.join();
                    }
                });

                Self {
                    runtime_dir,
                    calls,
                    stop,
                    streams,
                    thread: Some(thread),
                }
            }
        }

        impl Drop for FakeUserManager {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::SeqCst);
                for stream in self.streams.lock().unwrap().drain(..) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
                if let Some(thread) = self.thread.take() {
                    let _ = thread.join();
                }
                let _ = fs::remove_dir_all(&self.runtime_dir);
            }
        }

        #[test]
        fn places_pid_in_transient_scope_in_stead_slice_without_part_of() {
            let fake = FakeUserManager::start(Mode::Succeed);
            let id = HolderId::new("holder-42").unwrap();
            let outcome = place_in_runtime_dir(
                Some(fake.runtime_dir.as_path()),
                &id,
                12345,
                Duration::from_secs(5),
            );
            assert_eq!(
                outcome.placement,
                HolderPlacement::SystemdScope {
                    unit: "stead-holder-holder-42.scope".to_owned(),
                    slice: "stead.slice".to_owned(),
                }
            );
            assert_eq!(outcome.warning, None);

            let calls = fake.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            let call = &calls[0];
            assert!(call.subscribed_before_call);
            assert_eq!(call.name, "stead-holder-holder-42.scope");
            assert_eq!(call.mode, "fail");
            assert_eq!(call.aux_len, 0);
            assert!(!call.properties.contains_key("PartOf"));
            assert!(!call.properties.contains_key("BindsTo"));

            let slice: String = call.properties["Slice"].clone().try_into().unwrap();
            assert_eq!(slice, "stead.slice");
            let pids_variant = &call.properties["PIDs"];
            assert_eq!(pids_variant.value_signature().to_string(), "au");
            let pids: Vec<u32> = pids_variant.clone().try_into().unwrap();
            assert_eq!(pids, vec![12345]);
            let collect: String = call.properties["CollectMode"].clone().try_into().unwrap();
            assert_eq!(collect, "inactive-or-failed");
            let desc: String = call.properties["Description"].clone().try_into().unwrap();
            assert!(desc.contains("holder-42"), "{desc}");
        }

        #[test]
        fn falls_back_to_setsid_with_warning_on_error_failure_timeout_or_missing_manager() {
            let id = HolderId::new("fb-1").unwrap();

            // 1. Missing XDG_RUNTIME_DIR.
            let missing_env = place_in_runtime_dir(None, &id, 100, Duration::from_secs(2));
            assert_eq!(missing_env.placement, HolderPlacement::Setsid);
            assert!(
                missing_env
                    .warning
                    .as_deref()
                    .is_some_and(|w| w.contains("setsid")),
                "{missing_env:?}"
            );

            // 2. Missing systemd/private socket.
            let empty = place_in_runtime_dir(
                Some(Path::new("/definitely/missing/runtime-dir")),
                &id,
                100,
                Duration::from_secs(2),
            );
            assert_eq!(empty.placement, HolderPlacement::Setsid);
            assert!(empty.warning.is_some());

            // 3. D-Bus error from StartTransientUnit.
            let rejected_mgr = FakeUserManager::start(Mode::Reject("permission denied".to_owned()));
            let rejected = place_in_runtime_dir(
                Some(rejected_mgr.runtime_dir.as_path()),
                &id,
                100,
                Duration::from_secs(2),
            );
            assert_eq!(rejected.placement, HolderPlacement::Setsid);
            assert!(
                rejected
                    .warning
                    .as_deref()
                    .is_some_and(|w| w.contains("permission denied")),
                "{rejected:?}"
            );

            // 4. JobRemoved with "failed".
            let failed_mgr = FakeUserManager::start(Mode::JobFailed("failed".to_owned()));
            let failed = place_in_runtime_dir(
                Some(failed_mgr.runtime_dir.as_path()),
                &id,
                100,
                Duration::from_secs(2),
            );
            assert_eq!(failed.placement, HolderPlacement::Setsid);
            assert!(
                failed
                    .warning
                    .as_deref()
                    .is_some_and(|w| w.contains("failed")),
                "{failed:?}"
            );

            // 5. Hung JobRemoved times out cleanly.
            let hung_mgr = FakeUserManager::start(Mode::Hang);
            let hung = place_in_runtime_dir(
                Some(hung_mgr.runtime_dir.as_path()),
                &id,
                100,
                Duration::from_millis(150),
            );
            assert_eq!(hung.placement, HolderPlacement::Setsid);
            assert!(
                hung.warning
                    .as_deref()
                    .is_some_and(|w| w.contains("timed out")),
                "{hung:?}"
            );
        }

        #[test]
        fn places_pid_when_private_socket_stamps_well_known_systemd_sender() {
            // Real `systemd --user` calls `sd_bus_set_sender("org.freedesktop.systemd1")` on
            // `$XDG_RUNTIME_DIR/systemd/private`. Verify scope placement succeeds over that wire
            // format instead of tripping zbus's strict UniqueName check.
            let fake = FakeUserManager::start_with_systemd_sender(Mode::Succeed);
            let id = HolderId::new("sd-sender").unwrap();
            let outcome = place_in_runtime_dir(
                Some(fake.runtime_dir.as_path()),
                &id,
                54321,
                Duration::from_secs(5),
            );
            assert_eq!(
                outcome.placement,
                HolderPlacement::SystemdScope {
                    unit: "stead-holder-sd-sender.scope".to_owned(),
                    slice: "stead.slice".to_owned(),
                },
                "unexpected outcome: {outcome:?}"
            );
            assert_eq!(outcome.warning, None);
        }

        #[test]
        fn falls_back_from_broken_bus_socket_to_private_socket() {
            let fake = FakeUserManager::start_with_systemd_sender(Mode::Succeed);
            // Put a dead file at `$XDG_RUNTIME_DIR/bus` so the session-bus attempt fails to
            // connect and must fall back cleanly to `$XDG_RUNTIME_DIR/systemd/private`.
            fs::write(fake.runtime_dir.join("bus"), b"").unwrap();
            let id = HolderId::new("bus-fb").unwrap();
            let outcome = place_in_runtime_dir(
                Some(fake.runtime_dir.as_path()),
                &id,
                7777,
                Duration::from_secs(5),
            );
            assert_eq!(
                outcome.placement,
                HolderPlacement::SystemdScope {
                    unit: "stead-holder-bus-fb.scope".to_owned(),
                    slice: "stead.slice".to_owned(),
                },
                "unexpected outcome: {outcome:?}"
            );
            assert_eq!(outcome.warning, None);
        }

        #[test]
        fn strip_non_unique_p2p_sender_only_strips_well_known_senders() {
            fn build_msg(le: bool, sender: &str) -> (Vec<u8>, usize) {
                let write_u32 = |v: u32| if le { v.to_le_bytes() } else { v.to_be_bytes() };
                let mut fields = Vec::new();
                // Field 1: ReplySerial (code 5, sig 'u', value 1)
                fields.push(5);
                fields.extend_from_slice(&[1, b'u', 0]);
                fields.extend_from_slice(&write_u32(1));
                // Field 2: Signature (code 8, sig 'g', value "o")
                fields.push(8);
                fields.extend_from_slice(&[1, b'g', 0]);
                fields.push(1);
                fields.push(b'o');
                fields.push(0);
                // Align to 8 before Field 3: Sender (code 7, sig 's', value `sender`)
                while !fields.len().is_multiple_of(8) {
                    fields.push(0);
                }
                let sender_code_offset = 16 + fields.len();
                fields.push(7);
                fields.extend_from_slice(&[1, b's', 0]);
                fields.extend_from_slice(&write_u32(sender.len() as u32));
                fields.extend_from_slice(sender.as_bytes());
                fields.push(0);

                let fields_len = fields.len() as u32;
                while !fields.len().is_multiple_of(8) {
                    fields.push(0);
                }
                let mut msg = vec![if le { b'l' } else { b'B' }, 2, 0, 1];
                msg.extend_from_slice(&write_u32(0)); // body_len
                msg.extend_from_slice(&write_u32(1)); // serial
                msg.extend_from_slice(&write_u32(fields_len));
                msg.extend_from_slice(&fields);
                (msg, sender_code_offset)
            }

            for le in [true, false] {
                let (mut wk, off) = build_msg(le, "org.freedesktop.systemd1");
                assert_eq!(dbus_message_len(&wk[..16]), Some(wk.len()));
                strip_non_unique_p2p_sender(&mut wk);
                assert_eq!(
                    wk[off], 255,
                    "well-known sender should be stripped (le={le})"
                );

                let (mut uniq, off) = build_msg(le, ":1.42");
                strip_non_unique_p2p_sender(&mut uniq);
                assert_eq!(uniq[off], 7, "unique sender should be preserved (le={le})");

                let (mut bus, off) = build_msg(le, "org.freedesktop.DBus");
                strip_non_unique_p2p_sender(&mut bus);
                assert_eq!(
                    bus[off], 7,
                    "org.freedesktop.DBus sender should be preserved (le={le})"
                );
            }

            // Truncated or bad endian headers do not panic.
            assert_eq!(dbus_message_len(&[b'x'; 16]), None);
            let mut short = vec![b'l', 2, 0, 1];
            strip_non_unique_p2p_sender(&mut short);
        }
    }
}
