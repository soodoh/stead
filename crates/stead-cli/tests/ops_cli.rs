//! `stead doctor`, `stead service`, `stead stop` and `stead steady restart` as processes, against
//! a scripted fake Steady, or with a stub `steady` beside `stead` that says how it was run.

mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::pty::Pty;
use common::{FakeSteady, Scratch, write_script};
use serde_json::Value;
use stead_cli::build;
use stead_protocol::diagnostics::{
    DoctorPaths, DoctorReport, DoctorWarning, DoctorWarningKind, ServicePlacement,
};
use stead_protocol::handshake::Build;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, RequestError, ResponseBody};
use stead_protocol::settings::SettingsStatus;

const LINGERING: &str = "LINGERING IS OFF. Turn it on with: loginctl enable-linger $USER";

/// An isolated `STEAD_HOME`, and a `stead` whose sibling `steady` is a stub that notes each run.
struct World {
    scratch: Scratch,
}

impl World {
    fn new(name: &str) -> Self {
        let world = Self {
            scratch: Scratch::new(name),
        };
        fs::create_dir_all(world.bin()).unwrap();
        fs::create_dir_all(world.scratch.home()).unwrap();
        // A link, so that `stead` looks for `steady` beside the path it was run by, as after an
        // upgrade that replaces what the link leads to.
        symlink(env!("CARGO_BIN_EXE_stead"), world.stead_path()).unwrap();
        // Not bash, which macOS has as `/bin/sh`: run in a `Pty`, it makes that its controlling
        // terminal, and macOS then takes it away from the test once the stub exits.
        let shell = if Path::new("/bin/dash").exists() {
            "/bin/dash"
        } else {
            "/bin/sh"
        };
        write_script(
            &world.bin().join("steady"),
            &format!(
                "#!{shell}\n\
                 echo \"$@\" >> '{runs}'\n\
                 if [ \"$2\" = install ]; then echo 'WARNING: {LINGERING}' >&2; fi\n\
                 if [ \"$2\" = status ]; then echo 'service: not installed'; exit 1; fi\n",
                runs = world.scratch.root.join("runs").display(),
            ),
        );
        world
    }

    fn bin(&self) -> PathBuf {
        self.scratch.root.join("bin")
    }

    fn stead_path(&self) -> PathBuf {
        self.bin().join("stead")
    }

    fn file(&self, path: &str) -> PathBuf {
        self.scratch.home().join(path)
    }

    fn write(&self, path: &str, text: &str) {
        let path = self.file(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(self.stead_path());
        command
            .args(args)
            .env("STEAD_HOME", self.scratch.home())
            .env("HOME", &self.scratch.root)
            .env_remove("STEAD_THREAD")
            .env_remove("STEAD_PROJECT")
            .current_dir(&self.scratch.root);
        command
    }

    fn stead(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// How the stub `steady` was run, one line of arguments each time.
    fn runs(&self) -> Vec<String> {
        let runs = fs::read_to_string(self.scratch.root.join("runs")).unwrap_or_default();
        runs.lines().map(str::to_owned).collect()
    }

    fn listen(&self, build: Build) -> FakeSteady {
        FakeSteady::listen(self.scratch.socket(), build)
    }

    /// A fake Steady whose report has these warnings.
    fn healthy(&self, warnings: Vec<DoctorWarning>) -> FakeSteady {
        let steady = self.listen(build::current());
        steady.respond_with(move |body, _| {
            matches!(body, RequestBody::Doctor).then(|| {
                Outcome::Result(ResponseBody::Doctor {
                    report: Box::new(report(warnings.clone())),
                })
            })
        });
        steady
    }
}

fn report(warnings: Vec<DoctorWarning>) -> DoctorReport {
    let path = |name: &str| format!("/steady/{name}");
    DoctorReport {
        warnings,
        build: build::current(),
        paths: DoctorPaths {
            runtime: path("run"),
            data: path("data"),
            state: path("state"),
            config: path("config"),
            socket: path("steady.sock"),
            database: path("steady.db"),
            settings: path("steady.toml"),
            log: path("steady.log"),
        },
        holder_count: 2,
        harnesses: Vec::new(),
        settings_error: None,
        notification_backends: Vec::new(),
        placement: ServicePlacement::Setsid,
        lingering: Some(false),
        path: Some("/usr/bin".to_owned()),
        missing_from_path: Vec::new(),
        github_login: None,
        listener: None,
        web_push: None,
    }
}

fn warning(kind: DoctorWarningKind, message: &str) -> DoctorWarning {
    DoctorWarning {
        kind,
        message: message.to_owned(),
    }
}

fn other_build() -> Build {
    Build {
        version: build::current().version,
        git_sha: "0123456789012345678901234567890123456789".to_owned(),
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[track_caller]
fn assert_exit(output: &Output, code: i32) {
    assert_eq!(output.status.code(), Some(code), "{output:?}");
}

#[track_caller]
fn assert_contains(haystack: &str, needle: &str) {
    assert!(haystack.contains(needle), "no {needle:?} in:\n{haystack}");
}

#[test]
fn doctor_prints_the_lingering_warning_first_then_both_halves() {
    let world = World::new("doctor-lingering");
    let steady = world.healthy(vec![warning(DoctorWarningKind::LingeringOff, LINGERING)]);
    world.write(
        "state/client-state.json",
        r#"{ "focus_reports_seen": true }"#,
    );
    let output = world.stead(&["doctor"]);
    assert_exit(&output, 0);
    let out = text(&output.stdout);
    assert!(out.starts_with(&format!("WARNING: {LINGERING}\n")), "{out}");
    for line in [
        "\nstead\n",
        &format!("  build: {}", build::current().version),
        &format!(
            "  config: {}: none, so every setting has its default",
            world.file("config/config.toml").display()
        ),
        &format!(
            "  Device key: {}: none, since this Device has not paired",
            world.file("data/device.key").display()
        ),
        &format!(
            "  environments: {}: none",
            world.file("config/environments.toml").display()
        ),
        &format!("  socket: {}", world.scratch.socket().display()),
        "  focus reports: seen",
        "  Alt chords: none seen",
        "\nSteady\n",
        "  database: /steady/steady.db",
        "lingering: off",
    ] {
        assert_contains(&out, line);
    }
    assert_eq!(world.runs(), Vec::<String>::new());
    drop(steady);
}

#[test]
fn doctor_exits_1_and_names_each_broken_client_file() {
    let world = World::new("doctor-broken");
    let steady = world.healthy(Vec::new());
    world.write("config/config.toml", "[diff]\nlayout = 3\n");
    world.write("config/environments.toml", "[[environment]\n");
    world.write("data/device.key", "not a key\n");
    world.write("state/client-state.json", "{");
    let output = world.stead(&["doctor"]);
    assert_exit(&output, 1);
    let out = text(&output.stdout);
    for line in [
        "config.toml: refused: line 2",
        "environments.toml: refused: environments.toml line 1",
        "device.key: broken: ",
        "client-state.json: damaged",
    ] {
        assert_contains(&out, line);
    }
    // Steady's report is printed all the same.
    assert_contains(&out, "  database: /steady/steady.db");
    drop(steady);
}

#[test]
fn doctor_exits_1_when_steady_refuses_its_settings() {
    let world = World::new("doctor-settings");
    let mut refused = report(Vec::new());
    refused.settings_error = Some(SettingsStatus {
        file: "/steady/steady.toml".to_owned(),
        line: Some(1),
        message: "expected a table".to_owned(),
    });
    let steady = world.listen(build::current());
    steady.respond_with(move |body, _| {
        matches!(body, RequestBody::Doctor).then(|| {
            Outcome::Result(ResponseBody::Doctor {
                report: Box::new(refused.clone()),
            })
        })
    });
    let output = world.stead(&["doctor"]);
    assert_exit(&output, 1);
    assert_contains(&text(&output.stdout), "settings: refused: expected a table");
    drop(steady);
}

#[test]
fn doctor_says_as_json_what_it_found() {
    let world = World::new("doctor-json");
    let steady = world.healthy(Vec::new());
    world.write("config/config.toml", "[diff]\nlayout = 3\n");
    let output = world.stead(&["doctor", "--json"]);
    assert_exit(&output, 1);
    let out: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(out["client"]["focus_reports_seen"], false);
    assert_eq!(out["steady"]["report"]["holder_count"], 2);
    let errors = out["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{out}");
    assert_contains(errors[0].as_str().unwrap(), "config.toml");
    drop(steady);
}

#[test]
fn doctor_without_a_steady_checks_the_client_and_exits_4() {
    let world = World::new("doctor-down");
    let output = world.stead(&["doctor"]);
    assert_exit(&output, 4);
    let out = text(&output.stdout);
    assert!(out.starts_with("stead\n"), "{out}");
    assert_contains(&out, "Steady isn't running");
    assert_eq!(world.runs(), Vec::<String>::new());
    assert!(!world.scratch.socket().exists());
}

#[test]
fn doctor_exits_3_when_steady_is_of_another_build() {
    let world = World::new("doctor-mismatch");
    let steady = world.listen(other_build());
    let output = world.stead(&["doctor"]);
    assert_exit(&output, 3);
    assert_contains(&text(&output.stdout), "stead steady restart");
    drop(steady);
}

#[test]
fn service_runs_the_steady_beside_stead_and_passes_on_what_it_says() {
    let world = World::new("service");
    let install = world.stead(&["service", "install"]);
    assert_exit(&install, 0);
    assert_contains(&text(&install.stderr), &format!("WARNING: {LINGERING}"));
    assert_exit(&world.stead(&["service", "uninstall"]), 0);
    let status = world.stead(&["service", "status"]);
    assert_exit(&status, 1);
    assert_contains(&text(&status.stdout), "service: not installed");
    assert_eq!(
        world.runs(),
        ["service install", "service uninstall", "service status"]
    );
}

#[test]
fn stop_runs_steady_stop_and_confirms_all_first() {
    let world = World::new("stop");
    assert_exit(&world.stead(&["stop"]), 0);
    assert_eq!(world.runs(), ["stop"]);

    // Without a terminal there is no one to ask.
    let refused = world.stead(&["stop", "--all"]);
    assert_exit(&refused, 2);
    assert_contains(&text(&refused.stderr), "--yes");
    assert_eq!(world.runs(), ["stop"]);

    let mut declined = Pty::spawn(world.command(&["stop", "--all"]), false);
    declined.wait_until_shown("[y/N]");
    declined.send("n\r");
    assert_eq!(declined.wait().code(), Some(1));
    assert_eq!(world.runs(), ["stop"]);

    let mut confirmed = Pty::spawn(world.command(&["stop", "--all"]), false);
    confirmed.wait_until_shown("[y/N]");
    confirmed.send("y\r");
    assert_eq!(confirmed.wait().code(), Some(0));
    assert_exit(&world.stead(&["stop", "--all", "--yes"]), 0);
    assert_eq!(world.runs(), ["stop", "stop --all", "stop --all"]);
}

#[test]
fn what_acts_on_this_machine_refuses_a_remote_environment_and_json() {
    let world = World::new("ops-remote");
    for args in [
        &["stop", "--env", "vps"][..],
        &["service", "status", "--env", "vps"],
        &["stop", "--json"],
        &["service", "install", "--json"],
    ] {
        assert_exit(&world.stead(args), 2);
    }
    assert_eq!(world.runs(), Vec::<String>::new());
}

/// The paths of the `steady_restart` requests that `steady` got, each once however often it was
/// sent.
fn restarts(steady: &FakeSteady) -> Vec<String> {
    let mut seen = Vec::new();
    for request in steady.requests() {
        if let RequestBody::SteadyRestart { path } = request.body {
            let restart = (request.client_request_id, path);
            if !seen.contains(&restart) {
                seen.push(restart);
            }
        }
    }
    seen.into_iter().map(|(_, path)| path).collect()
}

#[test]
fn restart_names_the_steady_beside_stead_and_prints_the_new_build() {
    let world = World::new("restart-beside");
    let steady = world.listen(build::current());
    steady.restart_into(build::current());
    let output = world.stead(&["steady", "restart"]);
    assert_exit(&output, 0);
    let current = build::current();
    assert_contains(
        &text(&output.stdout),
        &format!("Steady restarted: {}", current.version),
    );
    assert_eq!(
        restarts(&steady),
        [world.bin().join("steady").to_str().unwrap()]
    );
    // It is only asked what it is.
    assert_eq!(world.runs(), ["--build"]);
    drop(steady);
}

#[test]
fn restart_gets_a_steady_of_another_build_onto_the_one_it_names() {
    let world = World::new("restart-mismatch");
    let steady = world.listen(other_build());
    steady.restart_into(build::current());
    let output = world.stead(&["steady", "restart", "--path", "next/steady", "--json"]);
    assert_exit(&output, 0);
    let out: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(out["build"]["git_sha"], build::current().git_sha.as_str());
    // A relative path is the client's, so it goes as an absolute one.
    let next = world
        .scratch
        .root
        .canonicalize()
        .unwrap()
        .join("next/steady");
    assert_eq!(restarts(&steady), [next.to_str().unwrap()]);
    drop(steady);
}

#[test]
fn restart_says_why_steady_could_not() {
    let world = World::new("restart-failed");
    let steady = world.listen(build::current());
    steady.respond_with(|body, _| {
        matches!(body, RequestBody::SteadyRestart { .. }).then(|| {
            Outcome::Error(RequestError {
                code: ErrorCode::RestartFailed,
                message: "cannot restart into /x/steady: it doesn't run".to_owned(),
                details: None,
            })
        })
    });
    let output = world.stead(&["steady", "restart", "--path", "/x/steady"]);
    assert_exit(&output, 2);
    assert_contains(&text(&output.stderr), "it doesn't run");
    drop(steady);
}

#[test]
fn restart_of_a_remote_environment_needs_a_path() {
    let world = World::new("restart-remote");
    let steady = world.listen(build::current());
    let output = world.stead(&["steady", "restart", "--env", "vps"]);
    assert_exit(&output, 2);
    assert_contains(&text(&output.stderr), "--path");
    assert_eq!(steady.requests(), []);
    drop(steady);
}

#[test]
fn restart_without_a_steady_does_not_start_one() {
    let world = World::new("restart-down");
    let output = world.stead(&["steady", "restart"]);
    assert_exit(&output, 4);
    assert_contains(&text(&output.stderr), "Steady isn't running");
    assert_eq!(world.runs(), Vec::<String>::new());
}

#[test]
fn restart_needs_a_steady_beside_stead_or_a_path() {
    let world = World::new("restart-none");
    let steady = world.listen(build::current());
    let stub = world.bin().join("steady");
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o644)).unwrap();
    // Nor beside what the link leads to, as far as this `stead` can tell: it is a copy.
    fs::remove_file(world.stead_path()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_stead"), world.stead_path()).unwrap();
    let output = world.stead(&["steady", "restart"]);
    assert_exit(&output, 2);
    assert_contains(&text(&output.stderr), "--path");
    assert_eq!(steady.requests(), []);
    drop(steady);
}

#[test]
fn restart_into_an_older_steady_does_not_come_back_as_a_newer_client() {
    let world = World::new("restart-older");
    let steady = world.listen(build::current());
    // A newer client that connects upgrades Steady, which would undo the restart.
    let older = Build {
        version: "0.0.0-older".to_owned(),
        ..other_build()
    };
    steady.restart_into(older.clone());
    let next = world.scratch.root.join("older/steady");
    let json = serde_json::to_string(&older).unwrap();
    write_script(&next, &format!("#!/bin/sh\necho '{json}'\n"));

    let output = world.stead(&["steady", "restart", "--path", next.to_str().unwrap()]);
    assert_exit(&output, 0);
    assert_contains(&text(&output.stdout), "0.0.0-older");
    assert_eq!(steady.hello_builds(), [build::current(), older]);
    drop(steady);
}

#[test]
fn doctor_does_not_wait_for_a_steady_that_stopped_on_request() {
    let world = World::new("doctor-stopped");
    let steady = world.healthy(Vec::new());
    steady.stop_at_next_doctor();
    let output = world.stead(&["doctor"]);
    assert_exit(&output, 4);
    assert_contains(
        &text(&output.stdout),
        "Steady stopped on request before it sent its report",
    );
    drop(steady);
}
