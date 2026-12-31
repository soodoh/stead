//! `steady doctor`: asks the running Steady for its report, and prints it. It never starts one.

use std::fmt::Write as _;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use stead_client::{Client, ClientConfig, ClientEvent};
use stead_protocol::diagnostics::{
    DoctorReport, DoctorSection, NotificationBackendState, ServicePlacement,
};
use stead_protocol::handshake::ClientKind;
use stead_protocol::harness::{HarnessBinary, HarnessInfo};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};

use crate::build;
use crate::paths::Paths;

/// How long Steady has for its report, which runs every Harness.
const TIMEOUT: Duration = Duration::from_secs(60);

/// The report of the Steady whose socket is at `paths`, or why there is none, for people.
pub fn report(paths: &Paths) -> Result<DoctorReport, String> {
    let socket = paths.socket();
    if let Err(error) = UnixStream::connect(&socket) {
        return Err(format!(
            "Steady isn't running: cannot connect to {}: {error}",
            socket.display()
        ));
    }
    let config = ClientConfig::local(build::current(), ClientKind::Other);
    let client = Client::connect_unix(config, socket);
    let asked = client.request(RequestBody::Doctor);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match client.events().recv_timeout(left) {
            Ok(ClientEvent::Response {
                request_id,
                outcome,
            }) if request_id == asked => {
                return match outcome {
                    Outcome::Result(ResponseBody::Doctor { report }) => Ok(*report),
                    Outcome::Result(other) => Err(format!("Steady answered with {other:?}")),
                    Outcome::Error(error) => Err(error.message),
                };
            }
            Ok(ClientEvent::Rejected { reason }) => {
                return Err(format!("Steady refused the connection: {reason:?}"));
            }
            Ok(ClientEvent::Unreachable { reason }) => return Err(reason),
            Ok(_) => {}
            Err(_) => return Err("Steady didn't answer in time".to_owned()),
        }
    }
}

/// The report as `steady doctor` prints it, with what is wrong first.
pub fn render(report: &DoctorReport) -> String {
    let mut text = String::new();
    // Writing to a `String` doesn't fail.
    let _ = write_report(&mut text, report);
    text
}

fn write_report(text: &mut String, report: &DoctorReport) -> std::fmt::Result {
    for warning in &report.warnings {
        writeln!(text, "WARNING: {}", warning.message)?;
    }
    if !report.warnings.is_empty() {
        writeln!(text)?;
    }
    let build = &report.build;
    writeln!(text, "build: {} ({})", build.version, build.git_sha)?;
    let paths = &report.paths;
    writeln!(text, "paths:")?;
    for (name, path) in [
        ("runtime", &paths.runtime),
        ("data", &paths.data),
        ("state", &paths.state),
        ("config", &paths.config),
        ("socket", &paths.socket),
        ("database", &paths.database),
        ("settings", &paths.settings),
        ("log", &paths.log),
    ] {
        writeln!(text, "  {name}: {path}")?;
    }
    writeln!(text, "holders: {}", report.holder_count)?;
    writeln!(text, "harnesses:")?;
    for harness in &report.harnesses {
        write_harness(text, harness)?;
    }
    match &report.settings_error {
        Some(error) => writeln!(text, "settings: refused: {}", error.message)?,
        None => writeln!(text, "settings: ok")?,
    }
    writeln!(text, "notifications:")?;
    for backend in &report.notification_backends {
        let state = match &backend.state {
            NotificationBackendState::Connecting => "connecting".to_owned(),
            NotificationBackendState::Ready { server } => format!("ready ({server})"),
            NotificationBackendState::Unavailable { reason } => format!("unavailable: {reason}"),
        };
        writeln!(text, "  {}: {state}", backend.name)?;
    }
    match &report.placement {
        ServicePlacement::Systemd { unit } => writeln!(text, "service: systemd unit {unit}")?,
        ServicePlacement::Setsid => writeln!(text, "service: setsid")?,
    }
    if let Some(lingering) = report.lingering {
        writeln!(text, "lingering: {}", if lingering { "on" } else { "off" })?;
    }
    writeln!(
        text,
        "PATH: {}",
        report.path.as_deref().unwrap_or("not set")
    )?;
    if !report.missing_from_path.is_empty() {
        let missing = report.missing_from_path.join(", ");
        writeln!(text, "not on PATH: {missing}")?;
    }
    if let Some(login) = report.github_login {
        writeln!(
            text,
            "GitHub login: {}",
            if login { "found" } else { "missing" }
        )?;
    }
    write_section(text, "listener", report.listener.as_ref())?;
    write_section(text, "web push", report.web_push.as_ref())
}

/// A Harness that is there or that the settings have a profile of, with each profile that runs
/// something else.
fn write_harness(text: &mut String, harness: &HarnessInfo) -> std::fmt::Result {
    let is_missing = matches!(harness.binary, HarnessBinary::Missing { .. });
    if is_missing && !harness.profiles.iter().any(|profile| profile.configured) {
        return Ok(());
    }
    let tested = harness.tested_versions.as_deref().unwrap_or("none");
    let describe = |binary: &HarnessBinary| match binary {
        HarnessBinary::Found {
            path,
            version: Some(version),
            tested: is_tested,
        } => {
            let verdict = if *is_tested { "tested" } else { "UNTESTED" };
            format!("{version} ({verdict}; tested: {tested}) at {path}")
        }
        HarnessBinary::Found { path, .. } => format!("unknown version at {path}"),
        HarnessBinary::Missing { looked_for } => {
            let looked_for = looked_for.as_deref().unwrap_or("no binary");
            format!("missing: {looked_for}")
        }
    };
    writeln!(text, "  {}: {}", harness.name, describe(&harness.binary))?;
    for profile in &harness.profiles {
        if profile.binary != harness.binary || is_missing && profile.configured {
            let binary = describe(&profile.binary);
            writeln!(text, "    profile {}: {binary}", profile.slug)?;
        }
    }
    Ok(())
}

fn write_section(
    text: &mut String,
    name: &str,
    section: Option<&DoctorSection>,
) -> std::fmt::Result {
    let Some(section) = section else {
        return Ok(());
    };
    writeln!(text, "{name}:")?;
    for line in &section.lines {
        writeln!(text, "  {line}")?;
    }
    Ok(())
}
