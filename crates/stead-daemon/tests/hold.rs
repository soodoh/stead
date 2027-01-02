//! Seam 3 holder integration tests: real detached `steady hold` processes driven through
//! the public `stead-holder` client API.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use stead_holder::client::{
    ClientError, HolderClient, HolderPlacement, HolderSpawnRequest, LinkClient, SpawnSpec,
    spawn_detached,
};
use stead_holder::paths::{HolderId, HolderPaths, SOCKET_ENV};
use stead_holder::pipe::HoldStarted;
use stead_holder::protocol::{
    self, ClientMessage, Decoder, HolderMessage, PROTOCOL_VERSION, Role, Signal,
};
use stead_holder::spool::{
    CommandId, ExitStatus, LinkId, OutputStream, Record, Seq, Spool, SpoolError, SpooledRecord,
};

const TIMEOUT: Duration = Duration::from_secs(25);

/// Isolated scratch directory that tracks any spawned holder PIDs so Drop cleans them up
/// even if a test fails.
struct Scratch {
    root: PathBuf,
    holder_pids: Vec<u32>,
}

impl Scratch {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Short name so Unix socket paths stay well under macOS's 104-byte sun_path limit.
        let root = std::env::temp_dir().join(format!(
            "sh-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self {
            root,
            holder_pids: Vec::new(),
        }
    }

    fn runtime_dir(&self) -> PathBuf {
        self.root.join("rt")
    }

    fn state_dir(&self) -> PathBuf {
        self.root.join("st")
    }

    fn holder_paths(&self, id: &HolderId) -> HolderPaths {
        HolderPaths::from_dirs(&self.runtime_dir(), &self.state_dir(), id)
    }

    fn spawn_request(&self, id: &str, spawn: SpawnSpec) -> HolderSpawnRequest {
        let id = HolderId::new(id).unwrap();
        let paths = self.holder_paths(&id);
        HolderSpawnRequest::new(env!("CARGO_BIN_EXE_steady"), id, paths, spawn)
    }

    fn track(&mut self, pid: u32) {
        self.holder_pids.push(pid);
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        for &pid in &self.holder_pids {
            // SAFETY: Cleaning up holder processes started by this test.
            unsafe {
                let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sh_spec(cwd: &Path, script: &str) -> SpawnSpec {
    SpawnSpec::new("/bin/sh", cwd).args(["-c", script])
}

fn process_exists(pid: u32) -> bool {
    // SAFETY: kill(pid, 0) checks process existence without delivering a signal.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn wait_until(timeout: Duration, mut predicate: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if predicate() {
            return true;
        }
        thread::sleep(Duration::from_millis(15));
    }
    predicate()
}

fn read_until_exit(
    client: &mut HolderClient,
) -> (Vec<u8>, Vec<u8>, Vec<CommandId>, Seq, ExitStatus) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut inputs = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("timed out waiting for exit record");
        match client.next_message_timeout(remaining).unwrap() {
            Some(HolderMessage::Record(rec)) => match rec.record {
                Record::Output {
                    stream: OutputStream::Stdout,
                    bytes,
                } => stdout.extend_from_slice(&bytes),
                Record::Output {
                    stream: OutputStream::Stderr,
                    bytes,
                } => stderr.extend_from_slice(&bytes),
                Record::InputWritten { command_id } => inputs.push(command_id),
                Record::Exit { status } => return (stdout, stderr, inputs, rec.seq, status),
                Record::LinkFrame { .. } | Record::Unknown { .. } => {}
            },
            Some(other) => panic!("unexpected holder message: {other:?}"),
            None => panic!("holder closed connection before exit record"),
        }
    }
}

#[test]
fn steady_hold_detaches_with_setsid_and_uses_xdg_paths() {
    let mut scratch = Scratch::new("xdg");
    let xdg_runtime = scratch.root.join("xr");
    let xdg_state = scratch.root.join("xs");

    let output = Command::new(env!("CARGO_BIN_EXE_steady"))
        .args([
            "hold",
            "--id",
            "xdg-1",
            "--",
            "/bin/sh",
            "-c",
            "printf 'ok'",
        ])
        .env_remove("STEAD_HOME")
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env("XDG_STATE_HOME", &xdg_state)
        .output()
        .expect("run steady hold");
    assert!(
        output.status.success(),
        "steady hold failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let started: HoldStarted = serde_json::from_slice(&output.stdout).expect("valid JSON");
    scratch.track(started.pid);
    assert_eq!(started.placement, HolderPlacement::Setsid);
    assert!(
        started
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("setsid")),
        "expected setsid fallback warning in HoldStarted, got {started:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("warning:") && stderr.contains("setsid"),
        "expected setsid fallback warning on stderr, got {stderr:?}"
    );

    let expected_socket = xdg_runtime.join("stead/h/xdg-1.sock");
    let expected_spool = xdg_state.join("stead/holders/xdg-1.spool");
    assert_eq!(started.socket, expected_socket);
    assert_eq!(started.spool, expected_spool);
    assert!(expected_socket.exists());
    assert!(expected_spool.exists());
    assert_eq!(
        fs::metadata(expected_socket.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&expected_socket).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Detached: new session (setsid), and forked again so not that session's leader.
    // SAFETY: getsid(2) is read-only.
    let (ours, theirs) = unsafe { (libc::getsid(0), libc::getsid(started.pid as libc::pid_t)) };
    assert_ne!(theirs, -1);
    assert_ne!(ours, theirs, "holder must run in its own session");
    assert_ne!(
        theirs, started.pid as libc::pid_t,
        "double-forked holder must not be a session leader"
    );

    let mut client = HolderClient::connect(&expected_socket).unwrap();
    assert_eq!(client.protocol_version(), PROTOCOL_VERSION);
    client.read_from(0).unwrap();
    let (stdout, stderr, _, exit_seq, status) = read_until_exit(&mut client);
    assert_eq!(stdout, b"ok");
    assert!(stderr.is_empty());
    assert_eq!(status, ExitStatus::Code(0));

    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
    assert!(!expected_spool.exists());
    assert!(!expected_socket.exists());
    assert!(wait_until(TIMEOUT, || !process_exists(started.pid)));
}

#[cfg(target_os = "linux")]
mod systemd_scope {
    use std::collections::BTreeMap;
    use std::os::unix::net::UnixListener;
    use std::process::Stdio;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    use stead_holder::pipe::HoldConfig;
    use stead_holder::protocol::PtySize;
    use stead_holder::scope::SLICE;
    use zbus::connection::Builder;
    use zbus::{Guid, OwnedObjectPath, OwnedVariant};

    use super::*;

    #[derive(Debug)]
    struct RecordedScopeCall {
        subscribed_before_call: bool,
        name: String,
        mode: String,
        properties: BTreeMap<String, OwnedVariant>,
        aux_len: usize,
        socket_existed_before_job_done: bool,
        pid_alive_during_call: bool,
    }

    #[derive(Clone)]
    enum FakeBehavior {
        Succeed { expected_socket: PathBuf },
        Reject(String),
        JobFailed(String),
    }

    struct FakeSystemdManager {
        behavior: FakeBehavior,
        subscribed: Arc<AtomicBool>,
        calls: Arc<Mutex<Vec<RecordedScopeCall>>>,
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
            let props: BTreeMap<String, OwnedVariant> = properties.into_iter().collect();
            let pid_alive_during_call = props
                .get("PIDs")
                .and_then(|v| Vec::<u32>::try_from(v.clone()).ok())
                .and_then(|pids| pids.first().copied())
                .is_some_and(process_exists);
            let socket_existed_before_job_done = match &self.behavior {
                FakeBehavior::Succeed { expected_socket } => expected_socket.exists(),
                _ => false,
            };
            self.calls.lock().unwrap().push(RecordedScopeCall {
                subscribed_before_call,
                name: name.clone(),
                mode,
                properties: props,
                aux_len: aux.len(),
                socket_existed_before_job_done,
                pid_alive_during_call,
            });
            match &self.behavior {
                FakeBehavior::Reject(msg) => Err(zbus::fdo::Error::Failed(msg.clone())),
                FakeBehavior::Succeed { .. } | FakeBehavior::JobFailed(_) => {
                    let result = match &self.behavior {
                        FakeBehavior::Succeed { .. } => "done".to_owned(),
                        FakeBehavior::JobFailed(status) => status.clone(),
                        FakeBehavior::Reject(_) => unreachable!(),
                    };
                    let job: OwnedObjectPath =
                        "/org/freedesktop/systemd1/job/101".try_into().unwrap();
                    let conn = conn.clone();
                    let job_for_signal = job.clone();
                    thread::spawn(move || {
                        zbus::block_on(async move {
                            let _ = conn
                                .emit_signal(
                                    None::<&str>,
                                    "/org/freedesktop/systemd1",
                                    "org.freedesktop.systemd1.Manager",
                                    "JobRemoved",
                                    &(101_u32, job_for_signal, name, result),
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
        runtime_dir: PathBuf,
        calls: Arc<Mutex<Vec<RecordedScopeCall>>>,
        stop: Arc<AtomicBool>,
        streams: Arc<Mutex<Vec<UnixStream>>>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl FakeUserManager {
        fn start(runtime_dir: PathBuf, behavior: FakeBehavior) -> Self {
            let systemd_dir = runtime_dir.join("systemd");
            fs::create_dir_all(&systemd_dir).unwrap();
            let socket_path = systemd_dir.join("private");
            let _ = fs::remove_file(&socket_path);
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
                            let behavior = behavior.clone();
                            let calls = Arc::clone(&thread_calls);
                            let stop_conn = Arc::clone(&thread_stop);
                            conn_threads.push(thread::spawn(move || {
                                let manager = FakeSystemdManager {
                                    behavior,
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
            let _ = fs::remove_file(self.runtime_dir.join("systemd/private"));
        }
    }

    fn run_hold_spec(xdg_runtime: &Path, config: &HoldConfig) -> (HoldStarted, String) {
        let json = serde_json::to_vec(config).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_steady"))
            .args(["hold", "--spec-stdin"])
            .env("XDG_RUNTIME_DIR", xdg_runtime)
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn steady hold");
        child.stdin.take().unwrap().write_all(&json).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "steady hold failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let started: HoldStarted = serde_json::from_slice(&output.stdout).expect("valid JSON");
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        (started, stderr)
    }

    #[test]
    fn steady_hold_places_pipe_and_pty_holders_in_systemd_scope_via_dbus() {
        for (label, pty) in [("pipe", None), ("pty", PtySize::new(80, 24))] {
            let mut scratch = Scratch::new(label);
            let id = HolderId::new(format!("scope-{label}")).unwrap();
            let paths = scratch.holder_paths(&id);
            let fake = FakeUserManager::start(
                scratch.root.join("xdg"),
                FakeBehavior::Succeed {
                    expected_socket: paths.socket.clone(),
                },
            );
            let mut spawn = sh_spec(&scratch.root, "printf 'scoped\\n'");
            spawn.pty = pty;
            let config = HoldConfig {
                id: id.clone(),
                paths: paths.clone(),
                spawn,
            };

            let (started, stderr) = run_hold_spec(&fake.runtime_dir, &config);
            scratch.track(started.pid);

            assert!(stderr.is_empty(), "{label}: unexpected stderr: {stderr:?}");
            assert_eq!(
                started.placement,
                HolderPlacement::SystemdScope {
                    unit: format!("stead-holder-{id}.scope"),
                    slice: SLICE.to_owned(),
                }
            );
            assert_eq!(started.warning, None);

            let calls = fake.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            let call = &calls[0];
            assert!(call.subscribed_before_call);
            assert_eq!(call.name, format!("stead-holder-{id}.scope"));
            assert_eq!(call.mode, "fail");
            assert_eq!(call.aux_len, 0);
            assert!(call.pid_alive_during_call);
            assert!(
                !call.socket_existed_before_job_done,
                "{label}: holder must wait for scope placement before binding socket and spawning child"
            );
            assert!(!call.properties.contains_key("PartOf"));
            assert!(!call.properties.contains_key("BindsTo"));
            let slice: String = call.properties["Slice"].clone().try_into().unwrap();
            assert_eq!(slice, SLICE);
            let pids: Vec<u32> = call.properties["PIDs"].clone().try_into().unwrap();
            assert_eq!(pids, vec![started.pid]);
            let collect: String = call.properties["CollectMode"].clone().try_into().unwrap();
            assert_eq!(collect, "inactive-or-failed");
            drop(calls);

            let mut client = HolderClient::connect(&started.socket).unwrap();
            client.read_from(0).unwrap();
            let (_, _, _, exit_seq, status) = read_until_exit(&mut client);
            assert_eq!(status, ExitStatus::Code(0));
            client.acknowledge(exit_seq).unwrap();
            assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
        }
    }

    #[test]
    fn steady_hold_falls_back_to_setsid_and_warns_when_scope_creation_fails() {
        for (label, behavior, expected_fragment) in [
            (
                "rej",
                FakeBehavior::Reject("cgroup delegation denied".to_owned()),
                "cgroup delegation denied",
            ),
            (
                "jfail",
                FakeBehavior::JobFailed("failed".to_owned()),
                "failed",
            ),
        ] {
            let mut scratch = Scratch::new(label);
            let id = HolderId::new(format!("fb-{label}")).unwrap();
            let paths = scratch.holder_paths(&id);
            let fake = FakeUserManager::start(scratch.root.join("xdg"), behavior);
            let config = HoldConfig {
                id,
                paths,
                spawn: sh_spec(&scratch.root, "printf 'fallback-ok'"),
            };

            let (started, stderr) = run_hold_spec(&fake.runtime_dir, &config);
            scratch.track(started.pid);

            assert_eq!(started.placement, HolderPlacement::Setsid);
            assert!(
                started
                    .warning
                    .as_deref()
                    .is_some_and(|w| w.contains(expected_fragment) && w.contains("setsid")),
                "{label}: unexpected warning: {:?}",
                started.warning
            );
            assert!(
                stderr.contains(expected_fragment) && stderr.contains("setsid"),
                "{label}: expected warning on stderr, got: {stderr:?}"
            );

            // Detached via double-fork + setsid.
            // SAFETY: getsid(2) is read-only.
            let (ours, theirs) =
                unsafe { (libc::getsid(0), libc::getsid(started.pid as libc::pid_t)) };
            assert_ne!(theirs, -1);
            assert_ne!(ours, theirs);
            assert_ne!(theirs, started.pid as libc::pid_t);

            let mut client = HolderClient::connect(&started.socket).unwrap();
            client.read_from(0).unwrap();
            let (stdout, _, _, exit_seq, status) = read_until_exit(&mut client);
            assert_eq!(stdout, b"fallback-ok");
            assert_eq!(status, ExitStatus::Code(0));
            client.acknowledge(exit_seq).unwrap();
            assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
        }
    }

    fn find_on_path(binary: &str) -> Option<PathBuf> {
        let path_var = std::env::var_os("PATH")?;
        std::env::split_paths(&path_var)
            .map(|dir| dir.join(binary))
            .find(|candidate| {
                candidate.is_absolute()
                    && fs::metadata(candidate).is_ok_and(|meta| {
                        meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
                    })
            })
    }

    fn live_user_manager_runtime_dir() -> Option<PathBuf> {
        let mut candidates = Vec::new();
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            candidates.push(PathBuf::from(dir));
        }
        // SAFETY: getuid(2) always succeeds.
        let uid = unsafe { libc::getuid() };
        let default_dir = PathBuf::from(format!("/run/user/{uid}"));
        if !candidates.contains(&default_dir) {
            candidates.push(default_dir);
        }
        candidates.into_iter().find(|dir| {
            let private = dir.join("systemd/private");
            UnixStream::connect(&private).is_ok()
        })
    }

    struct RealSystemdCleanup {
        systemctl: PathBuf,
        runtime_dir: PathBuf,
        units: Vec<String>,
    }

    impl RealSystemdCleanup {
        fn systemctl_cmd(&self, args: &[&str]) -> Command {
            let mut cmd = Command::new(&self.systemctl);
            cmd.arg("--user")
                .args(args)
                .env("XDG_RUNTIME_DIR", &self.runtime_dir)
                .env_remove("DBUS_SESSION_BUS_ADDRESS");
            cmd
        }
    }

    impl Drop for RealSystemdCleanup {
        fn drop(&mut self) {
            for unit in &self.units {
                let _ = self
                    .systemctl_cmd(&["stop", unit])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }

    #[test]
    fn transient_scope_placement_under_systemd_user_manager() {
        let runtime_dir = live_user_manager_runtime_dir();
        let systemd_run = find_on_path("systemd-run");
        let systemctl = find_on_path("systemctl");

        let (Some(runtime_dir), Some(systemd_run), Some(systemctl)) =
            (runtime_dir, systemd_run, systemctl)
        else {
            let ci_with_systemd = std::env::var_os("CI").is_some_and(|v| !v.is_empty())
                && Path::new("/run/systemd/system").exists();
            assert!(
                !ci_with_systemd,
                "a live systemd user manager, systemd-run, and systemctl are required on Linux CI \
                 when systemd is PID 1 so transient scope placement cannot be skipped"
            );
            eprintln!(
                "skipping transient_scope_placement_under_systemd_user_manager: \
                 no live systemd user manager is available in this environment"
            );
            return;
        };

        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let suffix = format!(
            "{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let holder_id = format!("ci-scope-{suffix}");
        let expected_scope = format!("stead-holder-{holder_id}.scope");
        let parent_unit = format!("stead-test-parent-{suffix}.service");

        let mut scratch = Scratch::new("realsd");
        let paths = scratch.holder_paths(&HolderId::new(&holder_id).unwrap());
        let started_file = scratch.root.join("started.json");
        let stderr_file = scratch.root.join("hold.stderr");
        let child_pid_file = scratch.root.join("child.pid");
        let parent_script = scratch.root.join("parent.sh");
        let child_script = scratch.root.join("child.sh");

        fs::write(
            &child_script,
            format!(
                "#!/bin/sh\nset -eu\nprintf '%s' \"$$\" > '{tmp}'\nmv '{tmp}' '{pid}'\nexec sleep 60\n",
                tmp = scratch.root.join("child.pid.tmp").display(),
                pid = child_pid_file.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&child_script, fs::Permissions::from_mode(0o755)).unwrap();

        fs::write(
            &parent_script,
            format!(
                "#!/bin/sh\nset -eu\nif [ ! -f '{started}' ]; then\n  '{steady}' hold --id '{id}' --socket '{sock}' --spool '{spool}' -- '{child}' > '{started_tmp}' 2> '{err}'\n  mv '{started_tmp}' '{started}'\nfi\nexec sleep 60\n",
                started = started_file.display(),
                started_tmp = scratch.root.join("started.json.tmp").display(),
                err = stderr_file.display(),
                steady = env!("CARGO_BIN_EXE_steady"),
                id = holder_id,
                sock = paths.socket.display(),
                spool = paths.spool.display(),
                child = child_script.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&parent_script, fs::Permissions::from_mode(0o755)).unwrap();

        let cleanup = RealSystemdCleanup {
            systemctl: systemctl.clone(),
            runtime_dir: runtime_dir.clone(),
            units: vec![parent_unit.clone(), expected_scope.clone()],
        };

        // Run a transient user service with default `KillMode=control-group` (NOT `process`) so
        // restarting it tears down its entire cgroup; the holder survives only because it placed
        // itself into `stead.slice/stead-holder-<id>.scope` with no `PartOf=`.
        let launch = Command::new(&systemd_run)
            .args([
                "--user",
                "--quiet",
                &format!("--unit={parent_unit}"),
                "--collect",
                "--service-type=simple",
                "--property=KillMode=control-group",
                "--property=TimeoutStopSec=5",
                &format!("--setenv=XDG_RUNTIME_DIR={}", runtime_dir.display()),
                "--",
            ])
            .arg(&parent_script)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .output()
            .expect("launch parent transient user service");
        assert!(
            launch.status.success(),
            "systemd-run --user failed ({}): {}",
            launch.status,
            String::from_utf8_lossy(&launch.stderr)
        );

        assert!(
            wait_until(TIMEOUT, || started_file.exists() && child_pid_file.exists()),
            "timed out waiting for holder inside transient service; stderr: {}",
            fs::read_to_string(&stderr_file).unwrap_or_default()
        );

        let stderr = fs::read_to_string(&stderr_file).unwrap_or_default();
        assert!(
            stderr.is_empty(),
            "unexpected fallback warning on stderr: {stderr:?}"
        );
        let started: HoldStarted =
            serde_json::from_str(&fs::read_to_string(&started_file).unwrap()).unwrap();
        scratch.track(started.pid);
        let child_pid: u32 = fs::read_to_string(&child_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();

        assert_eq!(
            started.placement,
            HolderPlacement::SystemdScope {
                unit: expected_scope.clone(),
                slice: SLICE.to_owned(),
            }
        );
        assert_eq!(started.warning, None);

        let expected_cgroup_fragment = format!("/{SLICE}/{expected_scope}");
        let holder_cgroup = fs::read_to_string(format!("/proc/{}/cgroup", started.pid)).unwrap();
        assert!(
            holder_cgroup.contains(&expected_cgroup_fragment),
            "expected holder cgroup to contain {expected_cgroup_fragment}, got:\n{holder_cgroup}"
        );
        let child_cgroup = fs::read_to_string(format!("/proc/{child_pid}/cgroup")).unwrap();
        assert!(
            child_cgroup.contains(&expected_cgroup_fragment),
            "expected child cgroup to contain {expected_cgroup_fragment}, got:\n{child_cgroup}"
        );

        let show = cleanup
            .systemctl_cmd(&[
                "show",
                &expected_scope,
                "-p",
                "Slice",
                "-p",
                "PartOf",
                "-p",
                "ActiveState",
            ])
            .output()
            .expect("systemctl --user show");
        assert!(
            show.status.success(),
            "systemctl --user show failed: {}",
            String::from_utf8_lossy(&show.stderr)
        );
        let props = String::from_utf8_lossy(&show.stdout);
        let prop_lines: Vec<&str> = props.lines().collect();
        let expected_slice_line = format!("Slice={SLICE}");
        assert!(
            prop_lines.contains(&expected_slice_line.as_str()),
            "{props}"
        );
        assert!(prop_lines.contains(&"PartOf="), "{props}");
        assert!(prop_lines.contains(&"ActiveState=active"), "{props}");

        let main_pid_before = cleanup
            .systemctl_cmd(&["show", &parent_unit, "-p", "MainPID", "--value"])
            .output()
            .expect("systemctl --user show MainPID");
        let main_pid_before = String::from_utf8_lossy(&main_pid_before.stdout)
            .trim()
            .to_owned();

        // Restart the parent service (`KillMode=control-group`): the parent gets a new MainPID
        // while the holder and its child keep running untouched.
        let restart = cleanup
            .systemctl_cmd(&["restart", &parent_unit])
            .output()
            .expect("systemctl --user restart");
        assert!(
            restart.status.success(),
            "systemctl --user restart failed: {}",
            String::from_utf8_lossy(&restart.stderr)
        );

        let main_pid_after = cleanup
            .systemctl_cmd(&["show", &parent_unit, "-p", "MainPID", "--value"])
            .output()
            .expect("systemctl --user show MainPID after restart");
        let main_pid_after = String::from_utf8_lossy(&main_pid_after.stdout)
            .trim()
            .to_owned();
        assert_ne!(
            main_pid_before, main_pid_after,
            "parent service should have restarted with a new MainPID"
        );
        assert!(
            process_exists(started.pid),
            "holder must survive parent service restart"
        );
        assert!(
            process_exists(child_pid),
            "child must survive parent service restart"
        );

        // Holder socket still responds cleanly; signal child, acknowledge exit, and verify cleanup.
        let mut client = HolderClient::connect(&started.socket).unwrap();
        client.read_from(0).unwrap();
        client.signal(Signal::Kill).unwrap();
        let (_, _, _, exit_seq, status) = read_until_exit(&mut client);
        assert_eq!(status, ExitStatus::Signal(libc::SIGKILL));
        client.acknowledge(exit_seq).unwrap();
        assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
        assert!(wait_until(TIMEOUT, || !process_exists(started.pid)));
    }
}

/// Helper invoked in a child process by `spool_survives_client_kill_and_holder_keeps_running`
/// so the test can send a real `SIGKILL` to a live connected client process.
#[test]
#[ignore = "helper process invoked by spool_survives_client_kill_and_holder_keeps_running"]
fn helper_client_process_for_sigkill() {
    let socket = PathBuf::from(std::env::var_os("STEAD_TEST_HOLDER_SOCKET").unwrap());
    let ready = PathBuf::from(std::env::var_os("STEAD_TEST_CLIENT_READY").unwrap());
    let mut client = HolderClient::connect(&socket).unwrap();
    client.read_from(0).unwrap();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("part1\n") {
        let Some(HolderMessage::Record(rec)) = client.next_message_timeout(TIMEOUT).unwrap() else {
            panic!("expected output record");
        };
        if let Record::Output {
            stream: OutputStream::Stdout,
            bytes,
        } = rec.record
        {
            seen.extend_from_slice(&bytes);
        }
    }
    fs::write(&ready, b"ready").unwrap();
    // Stay connected without acknowledging until the parent kills us with SIGKILL.
    thread::sleep(Duration::from_secs(60));
}

#[test]
fn spool_survives_client_kill_and_holder_keeps_running() {
    let mut scratch = Scratch::new("kill");
    let trigger = scratch.root.join("go");
    let client_ready = scratch.root.join("client_ready");
    let script = format!(
        "printf 'part1\\n'; while [ ! -f '{}' ]; do sleep 0.02; done; printf 'part2\\n'",
        trigger.display()
    );
    let req = scratch.spawn_request("kill-1", sh_spec(&scratch.root, &script));
    let spawned = spawn_detached(&req).unwrap();
    scratch.track(spawned.pid);

    // Launch a real separate OS client process, wait until it has read part1, then SIGKILL it.
    let mut client_proc = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "helper_client_process_for_sigkill",
            "--ignored",
            "--nocapture",
        ])
        .env("STEAD_TEST_HOLDER_SOCKET", &spawned.paths.socket)
        .env("STEAD_TEST_CLIENT_READY", &client_ready)
        .spawn()
        .expect("spawn helper client process");

    assert!(
        wait_until(TIMEOUT, || client_ready.exists()),
        "helper client never received part1"
    );
    // Kill the connected client process with SIGKILL before it acknowledges anything.
    client_proc.kill().unwrap();
    let status = client_proc.wait().unwrap();
    assert!(!status.success());

    // Holder still holds the spool lock while running.
    assert!(matches!(
        Spool::open(&spawned.paths.spool),
        Err(SpoolError::Locked)
    ));

    // Trigger part2 while NO client is connected.
    fs::write(&trigger, b"1").unwrap();

    // Reconnect with a brand-new client and read everything from cursor 0.
    let mut client2 = HolderClient::connect(&spawned.paths.socket).unwrap();
    client2.read_from(0).unwrap();
    let (stdout, stderr, _, exit_seq, status) = read_until_exit(&mut client2);
    assert_eq!(stdout, b"part1\npart2\n");
    assert!(stderr.is_empty());
    assert_eq!(status, ExitStatus::Code(0));

    client2.acknowledge(exit_seq).unwrap();
    assert_eq!(client2.next_message_timeout(TIMEOUT).unwrap(), None);
    assert!(!spawned.paths.spool.exists());
}

#[test]
fn reattach_reads_from_cursor_without_gaps_or_duplicates() {
    let mut scratch = Scratch::new("cur");
    let script = "\
i=1
while [ $i -le 10 ]; do
    printf 'line-%02d\\n' $i
    i=$((i + 1))
done
IFS= read -r _
while [ $i -le 20 ]; do
    printf 'line-%02d\\n' $i
    i=$((i + 1))
done
";
    let req = scratch.spawn_request("cur-1", sh_spec(&scratch.root, script));
    let (mut client1, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    client1.read_from(0).unwrap();
    let mut first_half = Vec::new();
    let mut seqs_seen = Vec::new();
    while !String::from_utf8_lossy(&first_half).contains("line-10\n") {
        let Some(HolderMessage::Record(rec)) = client1.next_message_timeout(TIMEOUT).unwrap()
        else {
            panic!("expected record");
        };
        seqs_seen.push(rec.seq);
        if let Record::Output {
            stream: OutputStream::Stdout,
            bytes,
        } = rec.record
        {
            first_half.extend_from_slice(&bytes);
        }
    }
    let last_seq_client1 = *seqs_seen.last().unwrap();
    // Acknowledge up to the first record (seq 1) and disconnect.
    client1.acknowledge(1).unwrap();
    // Give the holder a moment to process the ack before disconnecting, or verify via cursor check.
    drop(client1);

    // Reconnect and check CursorOutOfRange for cursors outside [acknowledged, last].
    let mut client2 = HolderClient::connect(&spawned.paths.socket).unwrap();
    // Wait until ack 1 is reflected (or test ahead cursor immediately).
    client2.read_from(last_seq_client1 + 50).unwrap();
    let msg = client2.next_message_timeout(TIMEOUT).unwrap();
    assert!(
        matches!(
            msg,
            Some(HolderMessage::CursorOutOfRange { cursor, .. }) if cursor == last_seq_client1 + 50
        ),
        "expected CursorOutOfRange for ahead cursor, got {msg:?}"
    );

    // Also acknowledge last_seq_client1, then test a behind cursor (cursor 0 < ack).
    if last_seq_client1 >= 1 {
        client2.acknowledge(last_seq_client1).unwrap();
        client2.read_from(0).unwrap();
        let behind = client2.next_message_timeout(TIMEOUT).unwrap();
        assert!(
            matches!(
                behind,
                Some(HolderMessage::CursorOutOfRange {
                    cursor: 0,
                    acknowledged,
                    ..
                }) if acknowledged == last_seq_client1
            ),
            "expected CursorOutOfRange for behind cursor, got {behind:?}"
        );
    }

    // Now resume from exact `last_seq_client1` and trigger the second half.
    client2.read_from(last_seq_client1).unwrap();
    client2
        .write_input(CommandId::new("cmd-more"), b"go\n")
        .unwrap();

    let mut second_half = Vec::new();
    let exit_seq = loop {
        let Some(HolderMessage::Record(rec)) = client2.next_message_timeout(TIMEOUT).unwrap()
        else {
            panic!("expected record");
        };
        seqs_seen.push(rec.seq);
        match rec.record {
            Record::Output {
                stream: OutputStream::Stdout,
                bytes,
            } => second_half.extend_from_slice(&bytes),
            Record::Exit { status } => {
                assert_eq!(status, ExitStatus::Code(0));
                break rec.seq;
            }
            _ => {}
        }
    };

    // Verify strictly consecutive seqs with zero gaps and zero duplicates.
    let expected_seqs: Vec<Seq> = (1..=exit_seq).collect();
    assert_eq!(seqs_seen, expected_seqs);

    // Verify combined stdout has lines 1..=20 in order with no gaps or duplicates.
    let mut combined = first_half;
    combined.extend_from_slice(&second_half);
    let expected_output: String = (1..=20).map(|i| format!("line-{i:02}\n")).collect();
    assert_eq!(String::from_utf8(combined).unwrap(), expected_output);

    client2.acknowledge(exit_seq).unwrap();
    assert_eq!(client2.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn input_is_written_once_despite_resends_and_reconnects() {
    let mut scratch = Scratch::new("once");
    let log_path = scratch.root.join("stdin.log");
    let script = format!(
        "\
while IFS= read -r line; do
    printf '%s\\n' \"$line\" >> '{}'
    printf 'echo:%s\\n' \"$line\"
    if [ \"$line\" = 'quit' ]; then
        break
    fi
done
",
        log_path.display()
    );
    let req = scratch.spawn_request("once-1", sh_spec(&scratch.root, &script));
    let (mut client1, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    client1.read_from(0).unwrap();
    // Send the same command id three times in rapid succession.
    for _ in 0..3 {
        client1
            .write_input(CommandId::new("cmd-1"), b"alpha\n")
            .unwrap();
    }

    // Wait until we see both InputWritten("cmd-1") and the child's echo.
    let mut seen_input_written = Vec::new();
    let mut seen_stdout = Vec::new();
    let mut cursor = 0;
    while !(seen_input_written.contains(&CommandId::new("cmd-1"))
        && String::from_utf8_lossy(&seen_stdout).contains("echo:alpha\n"))
    {
        let Some(HolderMessage::Record(rec)) = client1.next_message_timeout(TIMEOUT).unwrap()
        else {
            panic!("expected record");
        };
        cursor = rec.seq;
        match rec.record {
            Record::InputWritten { command_id } => seen_input_written.push(command_id),
            Record::Output {
                stream: OutputStream::Stdout,
                bytes,
            } => seen_stdout.extend_from_slice(&bytes),
            _ => {}
        }
    }

    // Disconnect and reconnect, re-sending cmd-1 again alongside new commands.
    drop(client1);
    let mut client2 = HolderClient::connect(&spawned.paths.socket).unwrap();
    client2.read_from(cursor).unwrap();
    client2
        .write_input(CommandId::new("cmd-1"), b"alpha\n")
        .unwrap();
    client2
        .write_input(CommandId::new("cmd-2"), b"beta\n")
        .unwrap();
    client2
        .write_input(CommandId::new("cmd-2"), b"beta\n")
        .unwrap();
    client2
        .write_input(CommandId::new("cmd-3"), b"quit\n")
        .unwrap();

    let (stdout2, stderr2, inputs2, exit_seq, status) = read_until_exit(&mut client2);
    assert_eq!(status, ExitStatus::Code(0));
    assert!(stderr2.is_empty());

    seen_input_written.extend(inputs2);
    assert_eq!(
        seen_input_written,
        [
            CommandId::new("cmd-1"),
            CommandId::new("cmd-2"),
            CommandId::new("cmd-3"),
        ]
    );

    seen_stdout.extend_from_slice(&stdout2);
    assert_eq!(
        String::from_utf8(seen_stdout).unwrap(),
        "echo:alpha\necho:beta\necho:quit\n"
    );

    // The child's own stdin log proves each command reached stdin exactly once.
    let recorded_stdin = fs::read_to_string(&log_path).unwrap();
    assert_eq!(recorded_stdin, "alpha\nbeta\nquit\n");

    client2.acknowledge(exit_seq).unwrap();
    assert_eq!(client2.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn exit_status_is_retained_until_acknowledged_then_cleaned_up() {
    let mut scratch = Scratch::new("exit");
    let script = "printf 'out-bytes'; printf 'err-bytes' >&2; exit 42";
    let req = scratch.spawn_request("exit-1", sh_spec(&scratch.root, script));
    let spawned = spawn_detached(&req).unwrap();
    scratch.track(spawned.pid);

    // Client 1 reads the full output + exit record, then disconnects WITHOUT acknowledging.
    {
        let mut client1 = HolderClient::connect(&spawned.paths.socket).unwrap();
        client1.read_from(0).unwrap();
        let (stdout, stderr, _, _, status) = read_until_exit(&mut client1);
        assert_eq!(stdout, b"out-bytes");
        assert_eq!(stderr, b"err-bytes");
        assert_eq!(status, ExitStatus::Code(42));
    }

    // The holder stays up until the exit is acknowledged, so client 2 reconnects and still
    // receives everything including Exit(Code(42)).
    let mut client2 = HolderClient::connect(&spawned.paths.socket).unwrap();
    client2.read_from(0).unwrap();
    let (stdout, stderr, _, exit_seq, status) = read_until_exit(&mut client2);
    assert_eq!(stdout, b"out-bytes");
    assert_eq!(stderr, b"err-bytes");
    assert_eq!(status, ExitStatus::Code(42));
    assert!(exit_seq >= 2);

    // Acknowledging exit_seq deletes spool and socket and ends the holder.
    client2.acknowledge(exit_seq).unwrap();
    assert_eq!(client2.next_message_timeout(TIMEOUT).unwrap(), None);
    assert!(!spawned.paths.spool.exists());
    assert!(!spawned.paths.socket.exists());
    assert!(wait_until(TIMEOUT, || !process_exists(spawned.pid)));
}

#[test]
fn continuous_output_flows_while_disconnected_without_pipe_stall_or_stdin_eof() {
    let mut scratch = Scratch::new("burst");
    let marker = scratch.root.join("burst_done");
    // Build a 1 KiB block using pure POSIX sh, write 512 KiB to stdout and 128 KiB to stderr
    // (far exceeding Linux 64 KiB and macOS 16 KiB pipe capacities), create the marker file,
    // and then read one line from stdin to prove stdin did NOT hit EOF while disconnected.
    let script = format!(
        "\
b='0123456789abcdef'
b=\"$b$b$b$b\"
b=\"$b$b$b$b\"
b=\"$b$b$b$b\"
i=0
while [ $i -lt 512 ]; do
    printf '%s' \"$b\"
    i=$((i + 1))
done
j=0
while [ $j -lt 128 ]; do
    printf '%s' \"$b\" >&2
    j=$((j + 1))
done
printf 'done' > '{}'
if IFS= read -r token; then
    printf 'stdin:%s\\n' \"$token\"
else
    printf 'stdin:EOF\\n'
fi
",
        marker.display()
    );

    let req = scratch.spawn_request("burst-1", sh_spec(&scratch.root, &script));
    // Spawn detached with ZERO clients connected.
    let spawned = spawn_detached(&req).unwrap();
    scratch.track(spawned.pid);

    // Wait for the child to finish writing all 640 KiB while no client is connected.
    assert!(
        wait_until(TIMEOUT, || marker.exists()),
        "child stalled while disconnected (marker never created)"
    );

    // Now connect, send input on stdin, and drain the entire spool.
    let mut client = HolderClient::connect(&spawned.paths.socket).unwrap();
    client.read_from(0).unwrap();
    client
        .write_input(CommandId::new("cmd-open"), b"still-alive\n")
        .unwrap();

    let (stdout, stderr, inputs, exit_seq, status) = read_until_exit(&mut client);
    assert_eq!(status, ExitStatus::Code(0));
    assert_eq!(inputs, [CommandId::new("cmd-open")]);

    let block = "0123456789abcdef".repeat(64);
    assert_eq!(block.len(), 1024);
    let mut expected_stdout = block.repeat(512).into_bytes();
    expected_stdout.extend_from_slice(b"stdin:still-alive\n");
    let expected_stderr = block.repeat(128).into_bytes();

    assert_eq!(stdout.len(), expected_stdout.len());
    assert_eq!(stdout, expected_stdout);
    assert_eq!(stderr.len(), expected_stderr.len());
    assert_eq!(stderr, expected_stderr);

    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn newer_steady_connection_replaces_older_and_rejected_does_not() {
    let mut scratch = Scratch::new("repl");
    let script = "\
while IFS= read -r line; do
    printf 'got:%s\\n' \"$line\"
    [ \"$line\" = 'done' ] && break
done
";
    let req = scratch.spawn_request("repl-1", sh_spec(&scratch.root, script));
    let (mut client1, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);
    client1.read_from(0).unwrap();

    // Incompatible protocol versions (both pre-v1 and future) must be Rejected and must NOT kick client1.
    for hello in [
        ClientMessage::Hello {
            protocol_version: 0,
            role: Role::Steady,
        },
        ClientMessage::Hello {
            protocol_version: 99,
            role: Role::Steady,
        },
        ClientMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: Role::Unknown(9),
        },
    ] {
        let mut raw = UnixStream::connect(&spawned.paths.socket).unwrap();
        raw.write_all(&protocol::encode(&hello).unwrap()).unwrap();
        raw.flush().unwrap();
        let mut decoder = Decoder::<HolderMessage>::new();
        let mut buf = [0u8; 1024];
        let n = raw.read(&mut buf).unwrap();
        decoder.push(&buf[..n]);
        let reply = decoder.next_message().unwrap();
        assert!(
            matches!(
                reply,
                Some(HolderMessage::Rejected {
                    protocol_version: PROTOCOL_VERSION,
                    ..
                })
            ),
            "expected Rejected, got {reply:?}"
        );
    }

    // client1 is still alive and receiving records.
    client1
        .write_input(CommandId::new("c1"), b"hello\n")
        .unwrap();
    let mut c1_stdout = Vec::new();
    let mut input_written = false;
    let mut cursor = 0;
    // The echo can be recorded before InputWritten, so drain both.
    while !(input_written && String::from_utf8_lossy(&c1_stdout).contains("got:hello\n")) {
        let Some(HolderMessage::Record(rec)) = client1.next_message_timeout(TIMEOUT).unwrap()
        else {
            panic!("client1 should still be active");
        };
        cursor = rec.seq;
        match rec.record {
            Record::InputWritten { .. } => input_written = true,
            Record::Output {
                stream: OutputStream::Stdout,
                bytes,
            } => c1_stdout.extend_from_slice(&bytes),
            _ => {}
        }
    }

    // Connecting a newer valid Steady client replaces client1 cleanly.
    let mut client2 = HolderClient::connect(&spawned.paths.socket).unwrap();
    assert_eq!(client1.next_message_timeout(TIMEOUT).unwrap(), None);

    client2.read_from(cursor).unwrap();
    client2
        .write_input(CommandId::new("c2"), b"done\n")
        .unwrap();
    let (c2_stdout, _, _, exit_seq, status) = read_until_exit(&mut client2);
    assert_eq!(c2_stdout, b"got:done\n");
    assert_eq!(status, ExitStatus::Code(0));

    client2.acknowledge(exit_seq).unwrap();
    assert_eq!(client2.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn signal_delivers_to_child_and_records_signal_exit() {
    let mut scratch = Scratch::new("sig");
    // `exec sleep 60` replaces the shell so sleep itself is the direct child killed by SIGTERM.
    let script = "printf 'ready\\n'; exec sleep 60";
    let req = scratch.spawn_request("sig-1", sh_spec(&scratch.root, script));
    let (mut client, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    client.read_from(0).unwrap();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("ready\n") {
        let Some(HolderMessage::Record(rec)) = client.next_message_timeout(TIMEOUT).unwrap() else {
            panic!("expected ready output");
        };
        if let Record::Output {
            stream: OutputStream::Stdout,
            bytes,
        } = rec.record
        {
            seen.extend_from_slice(&bytes);
        }
    }

    client.signal(Signal::Terminate).unwrap();
    let (_, _, _, exit_seq, status) = read_until_exit(&mut client);
    assert_eq!(status, ExitStatus::Signal(libc::SIGTERM));

    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn spawn_spec_applies_env_args_and_cwd_and_split_client_works() {
    let mut scratch = Scratch::new("spec");
    let workdir = scratch.root.join("sub/dir");
    fs::create_dir_all(&workdir).unwrap();
    let canonical_workdir = fs::canonicalize(&workdir).unwrap();

    let spec = SpawnSpec::new("/bin/sh", &workdir)
        .args(["-c", "printf '%s|%s|%s\\n' \"$(pwd)\" \"$STEAD_SECRET\" \"$1\"; IFS= read -r x; printf 'ack:%s\\n' \"$x\"", "sh", "arg-one"])
        .env("STEAD_SECRET", "top-secret-value");
    let req = scratch.spawn_request("spec-1", spec);
    let (client, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    let (mut reader, writer) = client.split();
    writer.read_from(0).unwrap();

    let writer_thread = thread::spawn(move || {
        writer
            .write_input(CommandId::new("cmd-split"), b"ping\n")
            .unwrap();
        writer
    });

    let mut stdout = Vec::new();
    let exit_seq = loop {
        match reader.next_message_timeout(TIMEOUT).unwrap() {
            Some(HolderMessage::Record(rec)) => match rec.record {
                Record::Output {
                    stream: OutputStream::Stdout,
                    bytes,
                } => stdout.extend_from_slice(&bytes),
                Record::Exit { status } => {
                    assert_eq!(status, ExitStatus::Code(0));
                    break rec.seq;
                }
                _ => {}
            },
            other => panic!("unexpected: {other:?}"),
        }
    };

    let expected = format!(
        "{}|top-secret-value|arg-one\nack:ping\n",
        canonical_workdir.display()
    );
    assert_eq!(String::from_utf8(stdout).unwrap(), expected);

    let writer = writer_thread.join().unwrap();
    writer.acknowledge(exit_seq).unwrap();
    assert_eq!(reader.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn spool_on_disk_retains_output_if_holder_crashes() {
    let mut scratch = Scratch::new("crash");
    let script = "printf 'before-crash\\n'; exec sleep 60";
    let req = scratch.spawn_request("crash-1", sh_spec(&scratch.root, script));
    let (mut client, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    client.read_from(0).unwrap();
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("before-crash\n") {
        let Some(HolderMessage::Record(rec)) = client.next_message_timeout(TIMEOUT).unwrap() else {
            panic!("expected output before crash");
        };
        if let Record::Output {
            stream: OutputStream::Stdout,
            bytes,
        } = rec.record
        {
            seen.extend_from_slice(&bytes);
        }
    }

    // Terminate child first so we don't leak a sleep process, wait for exit record, then SIGKILL holder.
    client.signal(Signal::Kill).unwrap();
    let (_, _, _, _, status) = read_until_exit(&mut client);
    assert_eq!(status, ExitStatus::Signal(libc::SIGKILL));
    drop(client);

    // Now abruptly SIGKILL the holder before Steady acknowledges.
    // SAFETY: killing the holder started by this test.
    unsafe {
        libc::kill(spawned.pid as libc::pid_t, libc::SIGKILL);
    }
    assert!(wait_until(TIMEOUT, || !process_exists(spawned.pid)));

    // Steady can open the dead holder's spool directly and drain every record.
    let mut spool = Spool::open(&spawned.paths.spool).unwrap();
    let records = spool.read_from(0, usize::MAX).unwrap();
    let mut drained_stdout = Vec::new();
    let mut saw_exit = None;
    for rec in records {
        match rec.record {
            Record::Output {
                stream: OutputStream::Stdout,
                bytes,
            } => drained_stdout.extend_from_slice(&bytes),
            Record::Exit { status } => saw_exit = Some(status),
            _ => {}
        }
    }
    assert_eq!(drained_stdout, b"before-crash\n");
    assert_eq!(saw_exit, Some(ExitStatus::Signal(libc::SIGKILL)));
}

#[test]
fn failed_spawn_cleans_up_files_and_duplicate_id_is_refused() {
    let mut scratch = Scratch::new("err");

    // Nonexistent binary must fail startup and leave no socket or spool behind.
    let bad_req = scratch.spawn_request(
        "bad-1",
        SpawnSpec::new("/definitely/no/such/stead-binary", &scratch.root),
    );
    let err = HolderClient::spawn(&bad_req)
        .err()
        .expect("spawn must fail");
    assert!(
        matches!(err, stead_holder::client::ClientError::SpawnFailed(_)),
        "{err}"
    );
    assert!(!bad_req.paths.socket.exists());
    assert!(!bad_req.paths.spool.exists());

    // Starting a second holder with an active holder's id must fail without disturbing the first.
    let req = scratch.spawn_request("dup-1", sh_spec(&scratch.root, "printf 'first\\n'"));
    let (mut client, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);

    let dup_err = spawn_detached(&req).unwrap_err();
    assert!(
        matches!(dup_err, stead_holder::client::ClientError::SpawnFailed(_)),
        "{dup_err}"
    );

    client.read_from(0).unwrap();
    let (stdout, _, _, exit_seq, status) = read_until_exit(&mut client);
    assert_eq!(stdout, b"first\n");
    assert_eq!(status, ExitStatus::Code(0));
    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
}

/// The next record `client` reads.
fn next_record(client: &mut HolderClient) -> SpooledRecord {
    match client.next_message_timeout(TIMEOUT).unwrap() {
        Some(HolderMessage::Record(rec)) => rec,
        other => panic!("expected a record, got {other:?}"),
    }
}

#[test]
fn a_child_finds_its_holders_socket_in_its_environment() {
    let mut scratch = Scratch::new("env");
    let script = format!("printf '%s' \"${SOCKET_ENV}\"");
    let req = scratch.spawn_request("env-1", sh_spec(&scratch.root, &script));
    let (mut client, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);
    client.read_from(0).unwrap();
    let (stdout, _, _, exit_seq, _) = read_until_exit(&mut client);
    assert_eq!(stdout, spawned.paths.socket.as_os_str().as_encoded_bytes());
    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
}

/// Sends each frame over a link shim of its own, returning once the holder has queued it.
fn send_over_shims(socket: &Path, frames: &[&[u8]]) {
    for frame in frames {
        let mut shim = LinkClient::connect(socket).unwrap();
        shim.send(frame).unwrap();
    }
}

#[test]
fn frames_sent_while_steady_is_away_reach_it_in_order_and_intact() {
    let mut scratch = Scratch::new("away");
    let req = scratch.spawn_request("away-1", sh_spec(&scratch.root, "exec sleep 60"));
    // No Steady has ever connected while the first two frames are sent.
    let spawned = spawn_detached(&req).unwrap();
    scratch.track(spawned.pid);
    let first: [&[u8]; 2] = [
        br#"{"method":"tools/call"}"#,
        b"two\nlines and \x00\xff bytes\n",
    ];
    send_over_shims(&spawned.paths.socket, &first);

    let mut client = HolderClient::connect(&spawned.paths.socket).unwrap();
    client.read_from(0).unwrap();
    assert_eq!(next_link_frame(&mut client).1, first[0]);
    let second = next_record(&mut client);
    assert!(
        matches!(&second.record, Record::LinkFrame { bytes, .. } if bytes == first[1]),
        "{second:?}"
    );

    // Steady goes away, as it does to restart, and two more frames are sent meanwhile.
    client.acknowledge(second.seq).unwrap();
    client.close();
    send_over_shims(&spawned.paths.socket, &[b"third", b"fourth"]);

    let mut client = HolderClient::connect(&spawned.paths.socket).unwrap();
    client.read_from(second.seq).unwrap();
    assert_eq!(next_link_frame(&mut client).1, b"third");
    assert_eq!(next_link_frame(&mut client).1, b"fourth");

    client.signal(Signal::Kill).unwrap();
    let (_, _, _, exit_seq, _) = read_until_exit(&mut client);
    client.acknowledge(exit_seq).unwrap();
    assert_eq!(client.next_message_timeout(TIMEOUT).unwrap(), None);
}

/// The next link frame among the records `client` reads, with the link it came over.
fn next_link_frame(client: &mut HolderClient) -> (LinkId, Vec<u8>) {
    loop {
        if let Record::LinkFrame { link, bytes } = next_record(client).record {
            return (link, bytes);
        }
    }
}

#[test]
fn steady_replies_reach_the_shim_that_sent_the_frame() {
    let mut scratch = Scratch::new("reply");
    let req = scratch.spawn_request("reply-1", sh_spec(&scratch.root, "exec sleep 60"));
    let (mut steady, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);
    steady.read_from(0).unwrap();

    // Two shims beside Steady, neither of which replaces it or the other.
    let mut first = LinkClient::connect(&spawned.paths.socket).unwrap();
    let mut second = LinkClient::connect(&spawned.paths.socket).unwrap();
    second.send(b"from second").unwrap();
    first.send(b"from first").unwrap();

    let (second_link, frame) = next_link_frame(&mut steady);
    assert_eq!(frame, b"from second");
    let (first_link, frame) = next_link_frame(&mut steady);
    assert_eq!(frame, b"from first");
    assert_ne!(first_link, second_link);

    steady.reply_link(first_link, b"to first").unwrap();
    steady
        .reply_link(second_link, b"to second\x00\xff")
        .unwrap();
    assert_eq!(
        first.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"to first"
    );
    assert_eq!(
        second.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"to second\x00\xff"
    );

    steady.signal(Signal::Kill).unwrap();
    let (_, _, _, exit_seq, _) = read_until_exit(&mut steady);
    // The exit is the spool's last record, so nothing more is queued behind it.
    let late = first.send(b"after exit").unwrap_err();
    assert!(
        matches!(late, ClientError::NotQueued | ClientError::Io(_)),
        "{late}"
    );
    steady.acknowledge(exit_seq).unwrap();
    assert_eq!(steady.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn steady_link_broadcast_reaches_existing_and_later_shims() {
    let mut scratch = Scratch::new("bcast");
    let req = scratch.spawn_request("bcast-1", sh_spec(&scratch.root, "exec sleep 60"));
    let (steady, spawned) = HolderClient::spawn(&req).unwrap();
    scratch.track(spawned.pid);
    steady.read_from(0).unwrap();

    // Shim connected before broadcast receives it once Steady sends it.
    let mut early = LinkClient::connect(&spawned.paths.socket).unwrap();
    steady.broadcast_link(b"cache-1").unwrap();
    assert_eq!(
        early.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-1"
    );

    // Shim connected later receives the retained latest broadcast right away.
    let mut late = LinkClient::connect(&spawned.paths.socket).unwrap();
    assert_eq!(
        late.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-1"
    );

    // An updated broadcast reaches both connected shims and replaces the retained frame.
    steady.broadcast_link(b"cache-2").unwrap();
    assert_eq!(
        early.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-2"
    );
    assert_eq!(
        late.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-2"
    );

    // Even while Steady is away, a newly connecting shim gets the last retained broadcast.
    steady.close();
    let mut while_away = LinkClient::connect(&spawned.paths.socket).unwrap();
    assert_eq!(
        while_away.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-2"
    );

    // Reconnecting Steady broadcasts a fresh frame to all connected shims.
    let mut steady = HolderClient::connect(&spawned.paths.socket).unwrap();
    steady.read_from(0).unwrap();
    steady.broadcast_link(b"cache-3").unwrap();
    assert_eq!(
        early.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-3"
    );
    assert_eq!(
        late.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-3"
    );
    assert_eq!(
        while_away.next_frame_timeout(TIMEOUT).unwrap().unwrap(),
        b"cache-3"
    );

    steady.signal(Signal::Kill).unwrap();
    let (_, _, _, exit_seq, _) = read_until_exit(&mut steady);
    steady.acknowledge(exit_seq).unwrap();
    assert_eq!(steady.next_message_timeout(TIMEOUT).unwrap(), None);
}

#[test]
fn a_link_shim_with_no_holder_to_reach_fails() {
    let scratch = Scratch::new("nohold");
    let error = LinkClient::connect(scratch.root.join("gone.sock"))
        .err()
        .expect("connect must fail");
    assert!(matches!(error, ClientError::Io(_)), "{error}");
}

#[test]
fn rapid_concurrent_steady_replacements_always_receive_welcome() {
    let mut scratch = Scratch::new("race");
    let req = scratch.spawn_request("race-1", sh_spec(&scratch.root, "exec sleep 60"));
    let spawned = spawn_detached(&req).unwrap();
    scratch.track(spawned.pid);

    let rounds = 100;
    let threads = 4;
    let barrier = Arc::new(Barrier::new(threads));
    let handles: Vec<_> = (0..threads)
        .map(|id| {
            let socket = spawned.paths.socket.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                for round in 0..rounds {
                    let client = HolderClient::connect(&socket).unwrap_or_else(|err| {
                        panic!("thread {id} round {round} failed handshake: {err:?}");
                    });
                    client.close();
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }

    let mut final_client = HolderClient::connect(&spawned.paths.socket).unwrap();
    final_client.read_from(0).unwrap();
    final_client.signal(Signal::Kill).unwrap();
    let (_, _, _, exit_seq, status) = read_until_exit(&mut final_client);
    assert_eq!(status, ExitStatus::Signal(libc::SIGKILL));
    final_client.acknowledge(exit_seq).unwrap();
    assert_eq!(final_client.next_message_timeout(TIMEOUT).unwrap(), None);
}
