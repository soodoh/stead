//! Asks a profile's Harness for its version again, once a sign-in Terminal has ended.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use stead_harness::launch::{HeadlessSession, ProbeKind, ProbeLaunchRequest, ProbeReport};

use crate::harnesses::adapter::HarnessAdapter;
use crate::projects::git;

use super::Context;

/// How long a probe may take.
const TIMEOUT: Duration = Duration::from_secs(10);

/// Re-probes the profile called `slug`, unless `is_stopping`, and logs what it found.
pub(super) fn reprobe(context: &Context, slug: &str, is_stopping: &dyn Fn() -> bool) {
    match probe(context, slug, is_stopping) {
        Ok(report) => tracing::info!(profile = slug, ?report, "re-probed after a sign-in"),
        Err(error) => tracing::warn!(profile = slug, %error, "cannot re-probe after a sign-in"),
    }
}

fn probe(
    context: &Context,
    slug: &str,
    is_stopping: &dyn Fn() -> bool,
) -> Result<ProbeReport, String> {
    let variable =
        |name: &str| (context.profiles.variables)(name).filter(|value| !value.is_empty());
    let profiles = context.profiles.current();
    let profile = profiles.find(slug).map_err(|error| error.to_string())?;
    let adapter = HarnessAdapter::new(
        profile.harness.protocol,
        Path::new("/"),
        &HeadlessSession::New { session_id: None },
    )
    .map_err(|error| error.to_string())?;
    let spec = adapter
        .probe_launch_spec(&ProbeLaunchRequest {
            profile: profiles
                .resolve(&profile)
                .map_err(|error| error.to_string())?,
            probe: ProbeKind::Version,
            cwd: variable("HOME")
                .map(PathBuf::from)
                .filter(|home| home.is_absolute() && home.is_dir())
                .unwrap_or_else(|| PathBuf::from("/")),
        })
        .map_err(|error| error.to_string())?;

    let mut command = Command::new(&spec.binary);
    command
        .args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(Stdio::null());
    for name in ["HOME", "PATH"] {
        if let Some(value) = variable(name) {
            command.env(name, value);
        }
    }
    command.envs(&spec.env);
    let stdout = git::run_cancellable(
        command,
        &format!("{} {}", spec.binary.display(), spec.args.join(" ")),
        Some(Instant::now() + TIMEOUT),
        true,
        Some(&context.upgrader),
        is_stopping,
    )?;
    adapter
        .parse_probe(ProbeKind::Version, &stdout)
        .map_err(|error| error.to_string())
}
