//! `stead doctor`: what is wrong with this Device's setup, and with the Steady it talks to. It
//! never starts one.
//!
//! Steady's own warnings come first, gravest first, so that the one about systemd lingering leads
//! the output. Then this Device's part, and the rest of Steady's report.

use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;
use stead_client::{
    ClientEvent, DeviceKeyStore, Environments, FileDeviceKeyStore, device_key_path,
    environments_path,
};
use stead_protocol::CloseReason;
use stead_protocol::diagnostics::DoctorReport;
use stead_protocol::handshake::Build;
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};

use super::link::{unexpected_response, write_json};
use super::{Cli, ExitStatus, Failure};
use crate::build;
use crate::config::{ClientFiles, ClientState, ClientStateFile, ConfigFile};
use crate::connect::{Connections, EnvironmentName, LocalConnectConfig, format_build};

/// How long Steady has for its report, which runs every Harness.
const REPORT_TIMEOUT: Duration = Duration::from_secs(60);

/// What this Device's part of the report says.
#[derive(Serialize)]
struct ClientChecks {
    build: Build,
    config: FileCheck,
    client_state: FileCheck,
    device_key: FileCheck,
    environments: FileCheck,
    socket: PathBuf,
    /// Whether `stead`'s TUI ever got a focus report from its terminal.
    focus_reports_seen: bool,
    /// Whether it ever got an Alt chord as one.
    alt_chords_seen: bool,
}

impl ClientChecks {
    fn files(&self) -> [(&'static str, &FileCheck); 4] {
        [
            ("config", &self.config),
            ("client state", &self.client_state),
            ("Device key", &self.device_key),
            ("environments", &self.environments),
        ]
    }
}

/// How one of this Device's files is.
#[derive(Serialize)]
struct FileCheck {
    /// Where it is, if the environment says.
    path: Option<PathBuf>,
    state: String,
    ok: bool,
}

impl FileCheck {
    /// Checks the file at `path` with `check`, which returns how it is, or what is wrong.
    fn of(path: io::Result<PathBuf>, check: impl FnOnce(&Path) -> Result<String, String>) -> Self {
        let (path, state) = match path {
            Ok(path) => {
                let state = check(&path);
                (Some(path), state)
            }
            Err(error) => (None, Err(error.to_string())),
        };
        Self {
            path,
            ok: state.is_ok(),
            state: state.unwrap_or_else(|wrong| wrong),
        }
    }

    fn line(&self) -> String {
        match &self.path {
            Some(path) => format!("{}: {}", path.display(), self.state),
            None => self.state.clone(),
        }
    }
}

/// Steady's part: its report, or why there is none and how `stead` exits for that.
#[derive(Serialize)]
struct SteadyChecks {
    report: Option<Box<DoctorReport>>,
    error: Option<String>,
    #[serde(skip)]
    status: Option<ExitStatus>,
}

#[derive(Serialize)]
struct Doctor {
    client: ClientChecks,
    steady: SteadyChecks,
    /// Every error, each on one line.
    errors: Vec<String>,
}

pub(super) fn run(
    cli: &Cli,
    local_config: LocalConnectConfig,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    let client = check_client(local_config.socket_path.clone());
    let steady = check_steady(local_config);
    let mut errors: Vec<String> = client
        .files()
        .into_iter()
        .filter(|(_, file)| !file.ok)
        .map(|(_, file)| file.line())
        .collect();
    let settings = steady
        .report
        .as_ref()
        .and_then(|it| it.settings_error.as_ref());
    errors.extend(settings.map(|error| format!("{}: {}", error.file, error.message)));
    errors.extend(steady.error.clone());
    let status = steady.status.unwrap_or(if errors.is_empty() {
        ExitStatus::Ok
    } else {
        ExitStatus::NegativeAnswer
    });
    let doctor = Doctor {
        client,
        steady,
        errors,
    };
    if cli.json {
        write_json(stdout, &doctor)?;
    } else {
        stdout
            .write_all(render(&doctor).as_bytes())
            .and_then(|()| stdout.flush())
            .map_err(|error| Failure::output(&error))?;
    }
    Ok(status)
}

fn check_client(socket: PathBuf) -> ClientChecks {
    let files = ClientFiles::from_env();
    let path = |pick: fn(&ClientFiles) -> &PathBuf| match &files {
        Ok(files) => Ok(pick(files).clone()),
        Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
    };
    let state: ClientState = path(|files| &files.client_state)
        .and_then(|path| ClientStateFile::new(path).load())
        .unwrap_or_default();
    ClientChecks {
        build: build::current(),
        config: FileCheck::of(path(|files| &files.config), check_config),
        client_state: FileCheck::of(path(|files| &files.client_state), check_client_state),
        device_key: FileCheck::of(device_key_path(), check_device_key),
        environments: FileCheck::of(environments_path(), check_environments),
        socket,
        focus_reports_seen: state.focus_reports_seen,
        alt_chords_seen: state.alt_chords_seen,
    }
}

fn check_config(path: &Path) -> Result<String, String> {
    let file = ConfigFile::open(path);
    if let Some(error) = file.error() {
        return Err(format!("refused: {}", error.summary()));
    }
    if !path.exists() {
        return Ok("none, so every setting has its default".to_owned());
    }
    let unknown: Vec<String> = file
        .current()
        .warnings
        .iter()
        .map(ToString::to_string)
        .collect();
    if unknown.is_empty() {
        Ok("ok".to_owned())
    } else {
        Ok(format!("ok, but {}", unknown.join(", ")))
    }
}

fn check_client_state(path: &Path) -> Result<String, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok("none yet".to_owned()),
        Err(error) => return Err(format!("it can't be read: {error}")),
    };
    match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text) {
        Ok(_) => Ok("ok".to_owned()),
        Err(error) => Err(format!("damaged, so stead takes it to be empty: {error}")),
    }
}

fn check_device_key(path: &Path) -> Result<String, String> {
    match FileDeviceKeyStore::new(path.to_owned()).load() {
        Ok(Some(_)) => Ok("ok".to_owned()),
        Ok(None) => Ok("none, since this Device has not paired".to_owned()),
        Err(error) => Err(format!("broken: {error}")),
    }
}

fn check_environments(path: &Path) -> Result<String, String> {
    let environments = Environments::load(path).map_err(|error| {
        let error = error.to_string();
        format!("refused: {}", error.trim().replace('\n', ", "))
    })?;
    let each: Vec<String> = environments
        .iter()
        .map(|environment| {
            let routes: Vec<String> = environment.routes.iter().map(|it| it.label()).collect();
            format!("{} ({})", environment.name, routes.join(", "))
        })
        .collect();
    if each.is_empty() {
        Ok("none".to_owned())
    } else {
        Ok(each.join("; "))
    }
}

fn check_steady(local_config: LocalConnectConfig) -> SteadyChecks {
    match report(local_config) {
        Ok(report) => SteadyChecks {
            report: Some(report),
            error: None,
            status: None,
        },
        Err(failure) => SteadyChecks {
            report: None,
            error: failure.message,
            status: Some(failure.status),
        },
    }
}

/// The report of the Steady that is running, if one is.
fn report(local_config: LocalConnectConfig) -> Result<Box<DoctorReport>, Failure> {
    let timeout = local_config.start_timeout;
    let socket = local_config.socket_path.clone();
    let connections = Connections::connect_local(local_config).map_err(|error| {
        let mut failure = Failure::connect(&error);
        if error.exit_status() == ExitStatus::SteadyUnreachable {
            failure.message = Some(format!(
                "Steady isn't running: cannot connect to {}",
                socket.display()
            ));
        }
        failure
    })?;
    connections
        .wait_connected(&EnvironmentName::Local, timeout)
        .map_err(|error| Failure::connect(&error))?;
    let client = connections
        .local()
        .expect("connect_local connects the local Environment");
    let asked = client.request(RequestBody::Doctor);
    let deadline = Instant::now() + REPORT_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match client.events().recv_timeout(left) {
            Ok(ClientEvent::Response {
                request_id,
                outcome,
            }) if request_id == asked => {
                return match outcome {
                    Outcome::Result(ResponseBody::Doctor { report }) => Ok(report),
                    Outcome::Result(_) => Err(unexpected_response()),
                    Outcome::Error(error) => Err(Failure::request(error.message)),
                };
            }
            Ok(ClientEvent::Rejected { reason }) => return Err(Failure::rejected(reason)),
            Ok(ClientEvent::Closed {
                reason: CloseReason::StoppedOnRequest,
            }) => {
                return Err(Failure::unreachable(
                    "Steady stopped on request before it sent its report",
                ));
            }
            Ok(_) => {}
            Err(_) => {
                return Err(Failure::unreachable(
                    "Steady didn't send its report in time",
                ));
            }
        }
    }
}

fn render(doctor: &Doctor) -> String {
    let report = doctor.steady.report.as_deref();
    let mut lines = Vec::new();
    for warning in report.into_iter().flat_map(|report| &report.warnings) {
        lines.push(format!("WARNING: {}", warning.message));
    }
    if !lines.is_empty() {
        lines.push(String::new());
    }
    let client = &doctor.client;
    lines.push("stead".to_owned());
    lines.push(format!("  build: {}", format_build(&client.build)));
    for (name, file) in client.files() {
        lines.push(format!("  {name}: {}", file.line()));
    }
    lines.push(format!("  socket: {}", client.socket.display()));
    let focus = if client.focus_reports_seen {
        "seen"
    } else {
        "none seen (a terminal reports only when its focus changes, and tmux needs \
         `focus-events on`)"
    };
    lines.push(format!("  focus reports: {focus}"));
    let alt = if client.alt_chords_seen {
        "seen"
    } else {
        "none seen (every Alt chord has a prefix form too)"
    };
    lines.push(format!("  Alt chords: {alt}"));
    lines.push(String::new());
    lines.push("Steady".to_owned());
    if let Some(error) = &doctor.steady.error {
        lines.push(error.clone());
    }
    let mut text = lines.join("\n");
    text.push('\n');
    if let Some(report) = report {
        text.push_str(&report.details());
    }
    text
}
