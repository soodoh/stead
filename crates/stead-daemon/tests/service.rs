//! Integration tests for `steady service install|uninstall|status` and upgraded `steady start`
//! service placement (systemd transient units on Linux, per-user bootstrap on macOS, setsid
//! fallback, minimal service environment Harness discovery, and symlinked binary upgrades).

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::process::{Scratch, wait_for_closed_then_disconnected};
use common::{NO_AUTO_TITLES, outcome, wait_for, write_script};
use stead_client::Client;
use stead_protocol::CloseReason;
use stead_protocol::harness::HarnessBinary;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};

fn install_fake_claude_version(dir: &Path) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let claude = dir.join("claude");
    write_script(&claude, r#"echo "2.1.0 (Claude Code)""#);
    claude
}

fn wait_for_socket(socket: &Path) {
    wait_for("Steady socket accepting", || {
        UnixStream::connect(socket).ok().map(|_| ())
    });
}

fn find_claude_binary(client: &Client) -> HarnessBinary {
    let req = client.request(RequestBody::HarnessList);
    match outcome(client, req) {
        Outcome::Result(ResponseBody::HarnessList { harnesses }) => {
            harnesses
                .into_iter()
                .find(|h| h.id == "claude")
                .expect("claude harness entry")
                .binary
        }
        other => panic!("HarnessList failed: {other:?}"),
    }
}

fn doctor_path(client: &Client) -> Option<String> {
    let req = client.request(RequestBody::Doctor);
    match outcome(client, req) {
        Outcome::Result(ResponseBody::Doctor { report }) => report.path,
        other => panic!("Doctor failed: {other:?}"),
    }
}

fn copy_steady_to(dest: &Path) {
    fs::create_dir_all(dest.parent().unwrap()).unwrap();
    let status = Command::new("cp")
        .arg(env!("CARGO_BIN_EXE_steady"))
        .arg(dest)
        .status()
        .unwrap();
    assert!(status.success(), "cp steady failed");
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;

    /// Sets up `$XDG_RUNTIME_DIR/systemd/private` and installs fake `systemctl`, `loginctl`, and
    /// `systemd-run` scripts in `fake_bin` that execute Steady inside a minimal `env -i`
    /// service environment.
    struct FakeSystemd {
        bin: PathBuf,
        systemctl_log: PathBuf,
        systemd_run_log: PathBuf,
        pidfile: PathBuf,
        unit_path: PathBuf,
    }

    impl FakeSystemd {
        fn install(scratch: &Scratch, linger: &str) -> Self {
            let runtime_systemd = scratch.root.join("xdg-runtime/systemd");
            fs::create_dir_all(&runtime_systemd).unwrap();
            fs::write(runtime_systemd.join("private"), "").unwrap();

            let bin = scratch.root.join("fake-systemd");
            fs::create_dir_all(&bin).unwrap();
            let systemctl_log = scratch.root.join("systemctl.log");
            let systemd_run_log = scratch.root.join("systemd-run.log");
            let pidfile = scratch.root.join("service.pid");
            let unit_path = scratch.root.join("xdg-config/systemd/user/steady.service");
            let user_home = scratch.root.join("user");
            fs::create_dir_all(&user_home).unwrap();

            write_script(&bin.join("loginctl"), &format!("echo {linger}"));

            write_script(
                &bin.join("systemctl"),
                &format!(
                    r#"set -eu
LOG="{log}"
PIDFILE="{pidfile}"
UNIT="{unit}"
USER_HOME="{user_home}"
printf '%s\n' "$*" >> "$LOG"
if [ "${{1:-}}" = "--user" ]; then shift; fi
cmd="${{1:-}}"
case "$cmd" in
  daemon-reload|enable|reset-failed)
    exit 0
    ;;
  is-enabled)
    if [ -f "$UNIT" ]; then echo "enabled"; exit 0; else echo "disabled"; exit 1; fi
    ;;
  is-active)
    if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
      if [ "${{2:-}}" != "--quiet" ]; then echo "active"; fi
      exit 0
    else
      if [ "${{2:-}}" != "--quiet" ]; then echo "inactive"; fi
      exit 3
    fi
    ;;
  disable)
    if [ -f "$PIDFILE" ]; then
      pid="$(cat "$PIDFILE")"
      kill -TERM "$pid" 2>/dev/null || true
      rm -f "$PIDFILE"
    fi
    exit 0
    ;;
  restart|start)
    if [ -f "$PIDFILE" ]; then
      pid="$(cat "$PIDFILE")"
      if kill -0 "$pid" 2>/dev/null; then
        kill -TERM "$pid" 2>/dev/null || true
        j=0
        while kill -0 "$pid" 2>/dev/null && [ "$j" -lt 200 ]; do
          sleep 0.05
          j=$((j + 1))
        done
      fi
      rm -f "$PIDFILE"
    fi
    set -- "HOME=$USER_HOME" "DBUS_SESSION_BUS_ADDRESS=unix:path=/nonexistent"
    exec_bin=""
    while IFS= read -r line; do
      case "$line" in
        ExecStart=*)
          rest="${{line#ExecStart=}}"
          exec_bin="${{rest% serve}}"
          exec_bin="${{exec_bin#:}}"
          exec_bin="${{exec_bin#\"}}"
          exec_bin="${{exec_bin%\"}}"
          ;;
        Environment=\"*\")
          kv="${{line#Environment=\"}}"
          kv="${{kv%\"}}"
          set -- "$@" "$kv"
          ;;
      esac
    done < "$UNIT"
    env -i "$@" "$exec_bin" serve </dev/null >/dev/null 2>&1 &
    echo $! > "$PIDFILE"
    exit 0
    ;;
esac"#,
                    log = systemctl_log.display(),
                    pidfile = pidfile.display(),
                    unit = unit_path.display(),
                    user_home = user_home.display(),
                ),
            );

            write_script(
                &bin.join("systemd-run"),
                &format!(
                    r#"set -eu
LOG="{log}"
PIDFILE="{pidfile}"
printf '%s\n' "$@" >> "$LOG"
printf '---\n' >> "$LOG"
n=$#
i=0
after=0
while [ "$i" -lt "$n" ]; do
  arg="$1"
  shift
  i=$((i + 1))
  if [ "$after" -eq 1 ]; then
    set -- "$@" "$arg"
  elif [ "$arg" = "--" ]; then
    after=1
  elif [ "${{arg#--setenv=}}" != "$arg" ]; then
    set -- "$@" "${{arg#--setenv=}}"
  fi
done
env -i "$@" </dev/null >/dev/null 2>&1 &
echo $! > "$PIDFILE"
exit 0"#,
                    log = systemd_run_log.display(),
                    pidfile = pidfile.display(),
                ),
            );

            Self {
                bin,
                systemctl_log,
                systemd_run_log,
                pidfile,
                unit_path,
            }
        }

        fn tracked_pid(&self) -> Option<i32> {
            fs::read_to_string(&self.pidfile).ok()?.trim().parse().ok()
        }
    }

    impl Drop for FakeSystemd {
        fn drop(&mut self) {
            if let Some(pid) = self.tracked_pid() {
                // SAFETY: terminates the test daemon started by the fake service manager.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    #[test]
    fn service_install_fails_without_systemd_user_manager() {
        let scratch = Scratch::new();
        let output = scratch.run(&["service", "install"]);
        assert!(!output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("steady serve") && stderr.contains("supervisor"),
            "expected supervisor instructions, got: {stderr}"
        );
    }

    #[test]
    fn service_install_records_env_warns_linger_refreshes_and_uninstall_preserves_holders() {
        let scratch = Scratch::new();
        scratch.configure(NO_AUTO_TITLES);
        let fake = FakeSystemd::install(&scratch, "no");

        let caller_only_bin = scratch.root.join("caller-only-bin");
        let fake_claude = install_fake_claude_version(&caller_only_bin);
        let initial_path = format!(
            "{}:{}:/usr/bin:/bin",
            caller_only_bin.display(),
            fake.bin.display()
        );

        let install = scratch
            .steady(&["service", "install"])
            .env("PATH", &initial_path)
            .env("XDG_CACHE_HOME", scratch.root.join("xdg-cache-1"))
            .output()
            .unwrap();
        assert!(install.status.success(), "{install:?}");

        let stderr = String::from_utf8_lossy(&install.stderr);
        assert!(
            stderr.contains("LINGERING IS OFF") && stderr.contains("loginctl enable-linger $USER"),
            "expected loud lingering warning, got: {stderr}"
        );

        let unit = fs::read_to_string(&fake.unit_path).expect("unit file written");
        assert!(unit.contains("Restart=on-failure\n"), "{unit}");
        assert!(unit.contains("OOMPolicy=continue\n"), "{unit}");
        assert!(unit.contains("KillMode=process\n"), "{unit}");
        assert!(
            unit.contains(&format!("Environment=\"PATH={initial_path}\"\n")),
            "{unit}"
        );
        assert!(
            unit.contains(&format!(
                "Environment=\"STEAD_HOME={}\"\n",
                scratch.home().display()
            )),
            "{unit}"
        );
        assert!(
            unit.contains(&format!(
                "Environment=\"XDG_CACHE_HOME={}\"\n",
                scratch.root.join("xdg-cache-1").display()
            )),
            "{unit}"
        );

        // Steady started in the minimal service environment finds the Harness only on caller PATH.
        wait_for_socket(&scratch.socket());
        let client = scratch.connect();
        assert!(
            matches!(
                find_claude_binary(&client),
                HarnessBinary::Found { ref path, .. } if path == &fake_claude.to_string_lossy()
            ),
            "expected claude found at {}",
            fake_claude.display()
        );
        drop(client);

        // Re-running `service install` refreshes PATH and XDG directories.
        let extra_bin = scratch.root.join("caller-extra-bin");
        fs::create_dir_all(&extra_bin).unwrap();
        let refreshed_path = format!("{}:{initial_path}", extra_bin.display());
        let reinstall = scratch
            .steady(&["service", "install"])
            .env("PATH", &refreshed_path)
            .env("XDG_CACHE_HOME", scratch.root.join("xdg-cache-2"))
            .output()
            .unwrap();
        assert!(reinstall.status.success(), "{reinstall:?}");
        let refreshed_unit = fs::read_to_string(&fake.unit_path).unwrap();
        assert!(
            refreshed_unit.contains(&format!("Environment=\"PATH={refreshed_path}\"\n")),
            "{refreshed_unit}"
        );
        assert!(
            refreshed_unit.contains(&format!(
                "Environment=\"XDG_CACHE_HOME={}\"\n",
                scratch.root.join("xdg-cache-2").display()
            )),
            "{refreshed_unit}"
        );
        wait_for_socket(&scratch.socket());
        let refreshed_client = scratch.connect();
        assert_eq!(doctor_path(&refreshed_client), Some(refreshed_path.clone()));

        // Uninstall stops Steady with stopped_on_request, leaves holders alive, and removes unit.
        let holder =
            scratch.spawn_orphan_holder("uninstall_survivor", Path::new("/bin/sleep"), &["60"]);
        let uninstall = scratch
            .steady(&["service", "uninstall"])
            .env("PATH", &refreshed_path)
            .output()
            .unwrap();
        assert!(uninstall.status.success(), "{uninstall:?}");
        wait_for_closed_then_disconnected(&refreshed_client, CloseReason::StoppedOnRequest);
        UnixStream::connect(&holder).expect("holder must survive steady service uninstall");
        assert!(!fake.unit_path.exists(), "unit file removed on uninstall");
        let calls = fs::read_to_string(&fake.systemctl_log).unwrap();
        assert!(calls.contains("--user daemon-reload"), "{calls}");
        assert!(calls.contains("--user enable steady.service"), "{calls}");
        assert!(calls.contains("--user restart steady.service"), "{calls}");
        assert!(
            calls.contains("--user disable --now steady.service"),
            "{calls}"
        );

        let status = scratch
            .steady(&["service", "status"])
            .env("PATH", &refreshed_path)
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
        assert!(String::from_utf8_lossy(&status.stdout).contains("not installed"));
    }

    #[test]
    fn service_install_uses_stable_symlink_survives_upgrade_and_status_reports_missing_binary() {
        let scratch = Scratch::new();
        scratch.configure(NO_AUTO_TITLES);
        let fake = FakeSystemd::install(&scratch, "yes");

        let v1 = scratch.root.join("releases/v1/steady");
        let v2 = scratch.root.join("releases/v2/steady");
        copy_steady_to(&v1);
        copy_steady_to(&v2);
        let stable_dir = scratch.root.join("stable");
        fs::create_dir_all(&stable_dir).unwrap();
        let stable = stable_dir.join("steady");
        symlink(&v1, &stable).unwrap();

        let path = format!("{}:/usr/bin:/bin", fake.bin.display());
        let install = Command::new(&stable)
            .args(["service", "install"])
            .env("STEAD_HOME", scratch.home())
            .env("PATH", &path)
            .env("HOME", scratch.root.join("user"))
            .env("XDG_RUNTIME_DIR", scratch.root.join("xdg-runtime"))
            .env("XDG_DATA_HOME", scratch.root.join("xdg-data"))
            .env("XDG_STATE_HOME", scratch.root.join("xdg-state"))
            .env("XDG_CONFIG_HOME", scratch.root.join("xdg-config"))
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .output()
            .unwrap();
        assert!(install.status.success(), "{install:?}");

        let unit = fs::read_to_string(&fake.unit_path).unwrap();
        assert!(
            unit.contains(&format!("ExecStart={} serve\n", stable.display())),
            "unit must invoke stable symlink path, not versioned target: {unit}"
        );
        assert!(!unit.contains("releases/v1"), "{unit}");

        wait_for_socket(&scratch.socket());
        let stop = scratch.run(&["stop"]);
        assert!(stop.status.success(), "{stop:?}");

        // Upgrade the symlink from v1 to v2 and delete v1 completely.
        fs::remove_file(&stable).unwrap();
        symlink(&v2, &stable).unwrap();
        fs::remove_dir_all(scratch.root.join("releases/v1")).unwrap();

        let status_ok = scratch
            .steady(&["service", "status"])
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(status_ok.status.success(), "{status_ok:?}");
        let stdout = String::from_utf8_lossy(&status_ok.stdout);
        assert!(
            stdout.contains(&format!("binary: {} (ok)", stable.display())),
            "{stdout}"
        );

        // Starting the existing unit now runs v2 cleanly.
        let restart = Command::new(fake.bin.join("systemctl"))
            .args(["--user", "restart", "steady.service"])
            .status()
            .unwrap();
        assert!(restart.success());
        wait_for_socket(&scratch.socket());
        let stop = scratch.run(&["stop"]);
        assert!(stop.status.success(), "{stop:?}");

        // Delete v2 so the stable symlink dangles: `service status` reports missing and exits 1.
        fs::remove_file(&v2).unwrap();
        let status_missing = scratch
            .steady(&["service", "status"])
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(
            !status_missing.status.success(),
            "status must fail when configured binary is missing: {status_missing:?}"
        );
        let stdout = String::from_utf8_lossy(&status_missing.stdout);
        assert!(stdout.contains("(missing)"), "{stdout}");
    }

    #[test]
    fn steady_start_uses_systemd_run_with_caller_env_and_falls_back_to_setsid() {
        let mut scratch = Scratch::new();
        scratch.configure(NO_AUTO_TITLES);
        let fake = FakeSystemd::install(&scratch, "yes");

        let caller_only_bin = scratch.root.join("caller-start-bin");
        let fake_claude = install_fake_claude_version(&caller_only_bin);
        let path = format!(
            "{}:{}:/usr/bin:/bin",
            caller_only_bin.display(),
            fake.bin.display()
        );

        let started = scratch
            .steady(&["start"])
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(started.status.success(), "{started:?}");
        let run_log = fs::read_to_string(&fake.systemd_run_log).expect("systemd-run was called");
        assert!(run_log.contains("--user"), "{run_log}");
        assert!(run_log.contains("--unit=steady-run-"), "{run_log}");
        assert!(
            run_log.contains("--property=OOMPolicy=continue"),
            "{run_log}"
        );
        assert!(run_log.contains("--property=KillMode=process"), "{run_log}");
        assert!(
            run_log.contains(&format!("--setenv=PATH={path}")),
            "{run_log}"
        );

        // The Steady started in systemd-run's minimal env finds `claude` on the caller's PATH.
        let client = scratch.connect();
        assert!(
            matches!(
                find_claude_binary(&client),
                HarnessBinary::Found { ref path, .. } if path == &fake_claude.to_string_lossy()
            ),
            "expected claude found at {}",
            fake_claude.display()
        );
        drop(client);

        let stop = scratch.run(&["stop"]);
        assert!(stop.status.success(), "{stop:?}");

        // Removing the systemd user manager socket makes `steady start` fall back to setsid.
        fs::remove_file(&fake.systemd_run_log).unwrap();
        fs::remove_file(scratch.root.join("xdg-runtime/systemd/private")).unwrap();
        let fallback = scratch
            .steady(&["start"])
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(fallback.status.success(), "{fallback:?}");
        assert!(
            !fake.systemd_run_log.exists(),
            "systemd-run must not run without a user manager"
        );
        scratch.detached = scratch.logged_pids().last().copied();
        UnixStream::connect(scratch.socket()).expect("setsid fallback Steady accepts");
        let stop = scratch.run(&["stop"]);
        assert!(stop.status.success(), "{stop:?}");
    }

    #[test]
    fn service_uninstall_waits_for_locked_steady_before_socket_binds() {
        use std::io::Write;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;
        use std::thread;
        use std::time::Duration;

        use stead_daemon::build;
        use stead_daemon::lock::InstanceLock;
        use stead_protocol::ControlFrame;
        use stead_protocol::Nonce;
        use stead_protocol::codec::{Frame, length_prefixed};
        use stead_protocol::handshake::{Capabilities, PROTOCOL_MAJOR, ServerHello};
        use stead_protocol::request::{Outcome, Request, RequestBody, Response, ResponseBody};

        let scratch = Scratch::new();
        let fake = FakeSystemd::install(&scratch, "yes");
        fs::create_dir_all(scratch.home()).unwrap();

        // Hold `steady.lock` BEFORE `steady.sock` exists so `accepts(&paths.socket())` is false
        // when `steady service uninstall` starts.
        let lock = InstanceLock::acquire(&scratch.home().join("steady.lock")).unwrap();
        let socket_path = scratch.socket();
        let (stopped_tx, stopped_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let _lock = lock;
            thread::sleep(Duration::from_millis(150));
            let listener = UnixListener::bind(&socket_path).unwrap();
            let (mut stream, _) = listener.accept().unwrap();

            let send = |stream: &mut UnixStream, frame: ControlFrame| {
                let bytes = length_prefixed::encode(&Frame::Control(frame)).unwrap();
                stream.write_all(&bytes).unwrap();
            };
            send(
                &mut stream,
                ControlFrame::ServerHello(ServerHello {
                    protocol_major: PROTOCOL_MAJOR,
                    build: build::current(),
                    environment_id: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap(),
                    capabilities: Capabilities::new(),
                    nonce: Nonce::from_bytes([0; Nonce::LEN]),
                }),
            );

            let mut decoder = length_prefixed::Decoder::new();
            let mut buf = [0_u8; 4096];
            let mut next_frame = |stream: &mut UnixStream| loop {
                if let Some(Frame::Control(frame)) = decoder.next_frame().unwrap() {
                    return frame;
                }
                let n = std::io::Read::read(stream, &mut buf).unwrap();
                assert!(n > 0, "unexpected EOF while waiting for stop request");
                decoder.push(&buf[..n]);
            };

            assert!(matches!(next_frame(&mut stream), ControlFrame::Hello(_)));
            send(&mut stream, ControlFrame::Welcome { device_id: None });
            let req = next_frame(&mut stream);
            assert!(matches!(
                req,
                ControlFrame::Request(Request {
                    id: 1,
                    body: RequestBody::SteadyStop { all: false },
                    ..
                })
            ));
            send(
                &mut stream,
                ControlFrame::Response(Response {
                    id: 1,
                    outcome: Outcome::Result(ResponseBody::SteadyStopping),
                }),
            );
            send(
                &mut stream,
                ControlFrame::Close {
                    reason: CloseReason::StoppedOnRequest,
                },
            );
            drop(stream);
            drop(listener);
            let _ = stopped_tx.send(());
            // `_lock` drops here, letting `steady service uninstall`'s `wait_until_stopped` finish.
        });

        let path = format!("{}:/usr/bin:/bin", fake.bin.display());
        let uninstall = scratch
            .steady(&["service", "uninstall"])
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(uninstall.status.success(), "{uninstall:?}");
        stopped_rx.recv_timeout(Duration::from_secs(2)).expect(
            "service uninstall must wait on steady.lock and stop Steady once its socket binds",
        );
        server.join().unwrap();
    }

    fn find_systemd_analyze() -> Option<PathBuf> {
        use std::os::unix::fs::PermissionsExt;

        let path_var = std::env::var_os("PATH")?;
        std::env::split_paths(&path_var)
            .map(|dir| dir.join("systemd-analyze"))
            .find(|candidate| {
                candidate.is_absolute()
                    && fs::metadata(candidate).is_ok_and(|meta| {
                        meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
                    })
            })
    }

    #[test]
    fn generated_systemd_units_pass_systemd_analyze_verify() {
        let Some(systemd_analyze) = find_systemd_analyze() else {
            let ci_set = std::env::var_os("CI").is_some_and(|value| !value.is_empty());
            assert!(
                !ci_set,
                "systemd-analyze is required when CI is set so unit verification cannot be skipped"
            );
            eprintln!(
                "skipping generated_systemd_units_pass_systemd_analyze_verify: \
                 systemd-analyze is not installed on PATH"
            );
            return;
        };

        for (label, dir_name) in [
            ("plain", "plain"),
            ("space", "with space"),
            ("percent", "pct%u"),
            ("dollar", "dir$USER"),
        ] {
            let scratch = Scratch::new();
            let runtime_dir = scratch.root.join("xdg-runtime");
            let runtime_systemd = runtime_dir.join("systemd");
            fs::create_dir_all(&runtime_systemd).unwrap();
            fs::write(runtime_systemd.join("private"), "").unwrap();

            let fake_bin = scratch.root.join("fake-systemd");
            fs::create_dir_all(&fake_bin).unwrap();
            write_script(&fake_bin.join("loginctl"), "echo yes");
            write_script(
                &fake_bin.join("systemctl"),
                "case \"${2:-}\" in\n  is-active) exit 3 ;;\n  *) exit 0 ;;\nesac",
            );

            let user_home = scratch.root.join("user");
            fs::create_dir_all(&user_home).unwrap();
            let xdg_config = scratch.root.join("xdg-config");
            let bin_dir = scratch.root.join(dir_name);
            fs::create_dir_all(&bin_dir).unwrap();
            let binary = bin_dir.join("steady");
            symlink(env!("CARGO_BIN_EXE_steady"), &binary).unwrap();

            let path = format!("{}:/usr/bin:/bin", fake_bin.display());
            let install = Command::new(&binary)
                .args(["service", "install"])
                .env("STEAD_HOME", scratch.home())
                .env("PATH", &path)
                .env("HOME", &user_home)
                .env("XDG_RUNTIME_DIR", &runtime_dir)
                .env("XDG_DATA_HOME", scratch.root.join("xdg-data"))
                .env("XDG_STATE_HOME", scratch.root.join("xdg-state"))
                .env("XDG_CONFIG_HOME", &xdg_config)
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
                .output()
                .unwrap();
            assert!(
                install.status.success(),
                "{label}: steady service install failed: {install:?}"
            );

            let unit_dir = xdg_config.join("systemd/user");
            let unit_path = unit_dir.join("steady.service");
            let unit = fs::read_to_string(&unit_path).expect("unit file written");

            let mut verify_cmd = Command::new(&systemd_analyze);
            verify_cmd
                .args(["--user", "--man=no", "verify"])
                .arg(&unit_path)
                .env("HOME", &user_home)
                .env("XDG_RUNTIME_DIR", &runtime_dir)
                .env("XDG_CONFIG_HOME", &xdg_config)
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent");
            if let Some(existing) = std::env::var_os("SYSTEMD_UNIT_PATH") {
                let mut paths = vec![unit_dir];
                paths.extend(std::env::split_paths(&existing));
                let joined = std::env::join_paths(paths).expect("join SYSTEMD_UNIT_PATH");
                verify_cmd.env("SYSTEMD_UNIT_PATH", joined);
            }
            let verify = verify_cmd.output().unwrap();
            let stdout = String::from_utf8_lossy(&verify.stdout);
            let stderr = String::from_utf8_lossy(&verify.stderr);
            assert!(
                verify.status.success() && stdout.is_empty() && stderr.is_empty(),
                "{label}: systemd-analyze verify failed (status={})\nstdout:\n{stdout}\nstderr:\n{stderr}\nunit:\n{unit}",
                verify.status,
            );

            let expected_exec_fragment = format!("{}/steady", dir_name.replace('%', "%%"));
            assert!(
                unit.contains(&expected_exec_fragment),
                "{label}: unit did not preserve invoked path ({expected_exec_fragment}):\n{unit}"
            );
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    struct FakeLaunchd {
        bin: PathBuf,
        pidfile: PathBuf,
        plist_path: PathBuf,
    }

    impl FakeLaunchd {
        fn install(scratch: &Scratch) -> Self {
            let bin = scratch.root.join("fake-launchd");
            fs::create_dir_all(&bin).unwrap();
            let pidfile = scratch.root.join("launchd.pid");
            let user_home = scratch.root.join("user");
            fs::create_dir_all(&user_home).unwrap();
            let plist_path = user_home.join("Library/LaunchAgents/dev.stead.steady.plist");

            // Minimal launchctl shim: launches the plist's ProgramArguments inside `env -i`
            // with ONLY HOME and the plist's EnvironmentVariables.
            write_script(
                &bin.join("launchctl"),
                &format!(
                    r#"set -eu
PIDFILE="{pidfile}"
USER_HOME="{user_home}"
cmd="${{1:-}}"
case "$cmd" in
  bootout)
    if [ -f "$PIDFILE" ]; then
      pid="$(cat "$PIDFILE")"
      kill -TERM "$pid" 2>/dev/null || true
      rm -f "$PIDFILE"
    fi
    exit 0
    ;;
  print)
    case "${{2:-}}" in
      */*/*)
        if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
          echo "state = running"
          exit 0
        fi
        exit 113
        ;;
      gui/*|user/*)
        echo "domain = ${{2}}"
        exit 0
        ;;
      *)
        exit 113
        ;;
    esac
    ;;
  bootstrap)
    plist="$3"
    # Extract ProgramArguments[0] and EnvironmentVariables from our generated plist XML.
    set -- "HOME=$USER_HOME"
    exec_bin=""
    mode=""
    key=""
    while IFS= read -r line; do
      trimmed="$(printf '%s' "$line" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
      case "$trimmed" in
        "<key>ProgramArguments</key>") mode="prog" ;;
        "<key>EnvironmentVariables</key>") mode="env" ;;
        "</array>"|"</dict>")
          if [ "$mode" = "prog" ] || [ "$mode" = "env" ]; then mode=""; fi
          ;;
        "<string>"*"</string>")
          val="${{trimmed#<string>}}"
          val="${{val%</string>}}"
          if [ "$mode" = "prog" ] && [ -z "$exec_bin" ]; then
            exec_bin="$val"
          elif [ "$mode" = "env" ] && [ -n "$key" ]; then
            set -- "$@" "$key=$val"
            key=""
          fi
          ;;
        "<key>"*"</key>")
          if [ "$mode" = "env" ]; then
            key="${{trimmed#<key>}}"
            key="${{key%</key>}}"
          fi
          ;;
      esac
    done < "$plist"
    env -i "$@" "$exec_bin" serve </dev/null >/dev/null 2>&1 &
    echo $! > "$PIDFILE"
    exit 0
    ;;
esac"#,
                    pidfile = pidfile.display(),
                    user_home = user_home.display(),
                ),
            );

            Self {
                bin,
                pidfile,
                plist_path,
            }
        }

        fn tracked_pid(&self) -> Option<i32> {
            fs::read_to_string(&self.pidfile).ok()?.trim().parse().ok()
        }
    }

    impl Drop for FakeLaunchd {
        fn drop(&mut self) {
            if let Some(pid) = self.tracked_pid() {
                // SAFETY: terminates the test daemon started by the fake launchctl.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }

    #[test]
    fn macos_service_install_symlink_upgrade_env_and_uninstall() {
        let scratch = Scratch::new();
        scratch.configure(NO_AUTO_TITLES);
        let fake = FakeLaunchd::install(&scratch);

        let v1 = scratch.root.join("releases/v1/steady");
        let v2 = scratch.root.join("releases/v2/steady");
        copy_steady_to(&v1);
        copy_steady_to(&v2);
        let stable_dir = scratch.root.join("stable");
        fs::create_dir_all(&stable_dir).unwrap();
        let stable = stable_dir.join("steady");
        symlink(&v1, &stable).unwrap();

        let caller_only_bin = scratch.root.join("caller-only-bin");
        let fake_claude = install_fake_claude_version(&caller_only_bin);
        let initial_path = format!(
            "{}:{}:/usr/bin:/bin",
            caller_only_bin.display(),
            fake.bin.display()
        );

        let install = Command::new(&stable)
            .args(["service", "install"])
            .env("STEAD_HOME", scratch.home())
            .env("PATH", &initial_path)
            .env("HOME", scratch.root.join("user"))
            .env("XDG_DATA_HOME", scratch.root.join("xdg-data"))
            .env("XDG_STATE_HOME", scratch.root.join("xdg-state"))
            .env("XDG_CONFIG_HOME", scratch.root.join("xdg-config"))
            .output()
            .unwrap();
        assert!(install.status.success(), "{install:?}");

        let plist = fs::read_to_string(&fake.plist_path).expect("plist written");
        assert!(plist.contains("<key>RunAtLoad</key>"), "{plist}");
        assert!(plist.contains("<key>KeepAlive</key>"), "{plist}");
        assert!(plist.contains("<key>AbandonProcessGroup</key>"), "{plist}");
        assert!(
            plist.contains(&format!("<string>{}</string>", stable.display())),
            "plist must invoke stable symlink path: {plist}"
        );
        assert!(!plist.contains("releases/v1"), "{plist}");

        wait_for_socket(&scratch.socket());
        let client = scratch.connect();
        assert!(matches!(
            find_claude_binary(&client),
            HarnessBinary::Found { ref path, .. } if path == &fake_claude.to_string_lossy()
        ));

        // Upgrade symlink v1 -> v2 and remove v1.
        fs::remove_file(&stable).unwrap();
        symlink(&v2, &stable).unwrap();
        fs::remove_dir_all(scratch.root.join("releases/v1")).unwrap();
        let status_ok = scratch
            .steady(&["service", "status"])
            .env("PATH", &initial_path)
            .output()
            .unwrap();
        assert!(status_ok.status.success(), "{status_ok:?}");

        // Uninstall stops Steady with stopped_on_request and leaves holders alive.
        let holder = scratch.spawn_orphan_holder(
            "macos_uninstall_survivor",
            Path::new("/bin/sleep"),
            &["60"],
        );
        let uninstall = scratch
            .steady(&["service", "uninstall"])
            .env("PATH", &initial_path)
            .output()
            .unwrap();
        assert!(uninstall.status.success(), "{uninstall:?}");
        wait_for_closed_then_disconnected(&client, CloseReason::StoppedOnRequest);
        UnixStream::connect(&holder).expect("holder survived macOS uninstall");
        assert!(!fake.plist_path.exists());

        // Re-install with v2 and a refreshed PATH, verify refreshed PATH, then delete v2 to check
        // missing-binary status detection.
        let extra_bin = scratch.root.join("caller-extra-bin");
        fs::create_dir_all(&extra_bin).unwrap();
        let refreshed_path = format!("{}:{initial_path}", extra_bin.display());
        let reinstall = Command::new(&stable)
            .args(["service", "install"])
            .env("STEAD_HOME", scratch.home())
            .env("PATH", &refreshed_path)
            .env("HOME", scratch.root.join("user"))
            .output()
            .unwrap();
        assert!(reinstall.status.success(), "{reinstall:?}");
        wait_for_socket(&scratch.socket());
        let refreshed_client = scratch.connect();
        assert_eq!(doctor_path(&refreshed_client), Some(refreshed_path));
        drop(refreshed_client);
        let _ = scratch.run(&["stop"]);
        fs::remove_file(&v2).unwrap();
        let status_missing = scratch
            .steady(&["service", "status"])
            .env("PATH", &initial_path)
            .output()
            .unwrap();
        assert!(!status_missing.status.success(), "{status_missing:?}");
        assert!(String::from_utf8_lossy(&status_missing.stdout).contains("(missing)"));
    }

    #[test]
    fn macos_steady_start_passes_caller_path_and_finds_harness() {
        let mut scratch = Scratch::new();
        scratch.configure(NO_AUTO_TITLES);
        let caller_only_bin = scratch.root.join("caller-macos-bin");
        let fake_claude = install_fake_claude_version(&caller_only_bin);
        let path = format!("{}:/usr/bin:/bin", caller_only_bin.display());

        let started = scratch
            .steady(&["start"])
            .env("PATH", &path)
            .output()
            .unwrap();
        assert!(started.status.success(), "{started:?}");
        scratch.detached = scratch.logged_pids().first().copied();

        let client = scratch.connect();
        assert!(matches!(
            find_claude_binary(&client),
            HarnessBinary::Found { ref path, .. } if path == &fake_claude.to_string_lossy()
        ));
        drop(client);
        let stop = scratch.run(&["stop"]);
        assert!(stop.status.success(), "{stop:?}");
    }
}
