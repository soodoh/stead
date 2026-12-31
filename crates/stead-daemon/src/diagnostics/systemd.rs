//! What systemd has to do with how Steady runs. There is none outside Linux.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use stead_protocol::diagnostics::ServicePlacement;

use crate::paths::current_uid;
use crate::profile::{Variables, find_on_path};
use crate::projects::git::run_cancellable;
use crate::upgrade::Upgrader;

/// How long `loginctl` may take.
const TIMEOUT: Duration = Duration::from_secs(10);

/// How this process is placed.
pub(super) fn placement() -> ServicePlacement {
    let unit = cfg!(target_os = "linux")
        .then(|| fs::read_to_string("/proc/self/cgroup").ok())
        .flatten()
        .and_then(|cgroups| user_unit(&cgroups));
    match unit {
        Some(unit) => ServicePlacement::Systemd { unit },
        None => ServicePlacement::Setsid,
    }
}

/// The unit of the systemd user manager that a process is in, by its `/proc/<pid>/cgroup`.
fn user_unit(cgroups: &str) -> Option<String> {
    // `0::<path>` in cgroup v2, and `<n>:name=systemd:<path>` in v1.
    let path = cgroups.lines().find_map(|line| {
        let (_, rest) = line.split_once(':')?;
        let (controllers, path) = rest.split_once(':')?;
        matches!(controllers, "" | "name=systemd").then_some(path)
    })?;
    let mut components = path.split('/');
    components.find(|it| it.starts_with("user@") && it.ends_with(".service"))?;
    components
        .rfind(|it| it.ends_with(".service") || it.ends_with(".scope"))
        .map(str::to_owned)
}

/// Whether a systemd user manager is present on Linux (`$XDG_RUNTIME_DIR/systemd/private` exists).
pub(crate) fn has_user_manager(var: impl Fn(&str) -> Option<OsString>) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let Some(runtime) = var("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) else {
        return false;
    };
    Path::new(&runtime).join("systemd/private").exists()
}

/// Parses stdout of `loginctl show-user <uid> --property=Linger --value`.
pub(crate) fn parse_linger(stdout: &[u8]) -> Option<bool> {
    match String::from_utf8_lossy(stdout).trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

/// Whether systemd keeps the user's services after they log out, or `None` where there is no
/// systemd user manager, or `loginctl` doesn't say.
pub(super) fn lingering(
    variables: &Variables,
    upgrader: &Upgrader,
    is_stopping: &dyn Fn() -> bool,
) -> Option<bool> {
    if !has_user_manager(|name| variables(name)) {
        return None;
    }
    let mut loginctl = Command::new(find_on_path("loginctl", &variables("PATH")?)?);
    loginctl
        .args(["show-user", &current_uid().to_string()])
        .args(["--property=Linger", "--value"])
        .stdin(Stdio::null());
    let printed = run_cancellable(
        loginctl,
        "loginctl show-user",
        Some(Instant::now() + TIMEOUT),
        true,
        Some(upgrader),
        is_stopping,
    )
    .inspect_err(|error| tracing::debug!(%error, "cannot tell whether lingering is on"))
    .ok()?;
    parse_linger(&printed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_unit_of_the_user_manager_counts() {
        let unit = |cgroups: &str| user_unit(cgroups);
        let manager = "0::/user.slice/user-1000.slice/user@1000.service";
        assert_eq!(
            unit(&format!("{manager}/app.slice/steady.service\n")),
            Some("steady.service".to_owned())
        );
        assert_eq!(
            unit(&format!("{manager}/app.slice/run-r1.scope")),
            Some("run-r1.scope".to_owned())
        );
        assert_eq!(
            unit(&format!(
                "12:cpu:/\n1:name=systemd:{}/a.scope",
                &manager[3..]
            )),
            Some("a.scope".to_owned())
        );
        // A login session, a system service, and a container.
        assert_eq!(unit("0::/user.slice/user-1000.slice/session-3.scope"), None);
        assert_eq!(unit("0::/system.slice/steady.service"), None);
        assert_eq!(unit("0::/"), None);
        assert_eq!(unit(manager), None);
    }
}
