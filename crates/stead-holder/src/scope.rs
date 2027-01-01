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
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::pin::{Pin, pin};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};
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

    /// Bounds the entire D-Bus scope placement exchange so a wedged user manager never stalls
    /// holder startup.
    pub(super) const SCOPE_TIMEOUT: Duration = Duration::from_secs(5);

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
        let conn = connect_user_manager(private_path, bus_path, timeout).await?;
        place_on_connection(&conn, id, pid).await
    }

    async fn connect_user_manager(
        private_path: &Path,
        bus_path: &Path,
        timeout: Duration,
    ) -> Result<Connection, String> {
        let private_err = match UnixStream::connect(private_path) {
            Ok(stream) => {
                match Builder::unix_stream(stream)
                    .p2p()
                    .method_timeout(timeout)
                    .build()
                    .await
                {
                    Ok(conn) => return Ok(conn),
                    Err(err) => format!(
                        "D-Bus handshake on {} failed: {err}",
                        private_path.display()
                    ),
                }
            }
            Err(err) => format!("cannot connect to {}: {err}", private_path.display()),
        };

        // Fall back to the user's session bus inside the same XDG_RUNTIME_DIR if available.
        if bus_path.exists()
            && let Ok(stream) = UnixStream::connect(bus_path)
            && let Ok(conn) = Builder::unix_stream(stream)
                .method_timeout(timeout)
                .build()
                .await
        {
            return Ok(conn);
        }

        Err(private_err)
    }

    async fn place_on_connection(
        conn: &Connection,
        id: &HolderId,
        pid: u32,
    ) -> Result<String, String> {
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
        let rule = rule
            .build()
            .map_err(|err| format!("invalid JobRemoved match rule: {err}"))?;
        let mut job_removed = MessageStream::for_match_rule(rule, conn, None)
            .await
            .map_err(|err| format!("cannot watch JobRemoved signals: {err}"))?;

        conn.call_method(dest, SYSTEMD_PATH, Some(SYSTEMD_MANAGER), "Subscribe", &())
            .await
            .map_err(|err| format!("systemd Subscribe failed: {err}"))?;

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
            .map_err(|err| format!("StartTransientUnit({unit}) failed: {err}"))?;
        let job_path: OwnedObjectPath = reply
            .body()
            .deserialize()
            .map_err(|err| format!("invalid StartTransientUnit reply: {err}"))?;

        while let Some(item) = job_removed.next().await {
            let msg = item.map_err(|err| format!("error reading JobRemoved signal: {err}"))?;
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
                return Err(format!(
                    "systemd scope job for {unit} ended with {result:?}"
                ));
            }
        }

        Err(format!(
            "D-Bus connection closed before JobRemoved for {unit}"
        ))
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

        use super::super::linux::place_in_runtime_dir;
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

        impl FakeUserManager {
            fn start(mode: Mode) -> Self {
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
                                        let Ok(conn) = Builder::unix_stream(stream)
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
    }
}
