//! Waiting for a home's Harnesses to end, and what a timed-out test says about the holders,
//! processes and paths it was waiting on.
//!
//! `common/mod.rs` must only declare this module and never use it, or `check:stress` would stress
//! every binary that imports `common` after each edit here, and not only those that use it.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{Home, PATIENCE, wait_for_or};

/// Waiting for the Harnesses on a [`Home`] to end.
pub trait WaitForNoProcess {
    /// Waits until no Harness runs on this home.
    #[track_caller]
    fn wait_for_no_process(&self);

    /// Waits until no Harness runs on this home, reporting `context`, remaining holder sockets
    /// and spools, and `details` if the wait times out.
    #[track_caller]
    fn wait_for_no_process_with(&self, context: &str, details: impl FnOnce() -> String);
}

impl WaitForNoProcess for Home {
    #[track_caller]
    fn wait_for_no_process(&self) {
        wait(self, None, String::new);
    }

    #[track_caller]
    fn wait_for_no_process_with(&self, context: &str, details: impl FnOnce() -> String) {
        wait(self, Some(context), details);
    }
}

#[track_caller]
fn wait(home: &Home, context: Option<&str>, details: impl FnOnce() -> String) {
    let start = Instant::now();
    wait_for_or(
        || home.holder_sockets().is_empty().then_some(()),
        || timeout_message(home, context, start.elapsed(), &details()),
    );
}

fn timeout_message(home: &Home, context: Option<&str>, elapsed: Duration, details: &str) -> String {
    let mut out =
        format!("the end of the process never came (elapsed={elapsed:?}, timeout={PATIENCE:?}");
    if let Some(context) = context {
        let _ = write!(out, ", context={context}");
    }
    let _ = writeln!(out, ")");
    write_diagnostic_dir(
        &mut out,
        "holder sockets",
        &home.holder_sockets_dir(),
        home.holder_sockets(),
        describe_socket,
    );
    write_diagnostic_dir(
        &mut out,
        "holder spools",
        &home.spools_dir(),
        home.spools(),
        describe_spool,
    );
    if !details.is_empty() {
        let _ = write!(out, "{details}");
        if !details.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn write_diagnostic_dir(
    out: &mut String,
    label: &str,
    dir: &Path,
    mut entries: Vec<PathBuf>,
    describe: impl Fn(&Path) -> String,
) {
    entries.sort();
    let _ = write!(out, "  {label} {}:", dir.display());
    if entries.is_empty() {
        let _ = writeln!(out, " []");
        return;
    }
    let _ = writeln!(out);
    for entry in &entries {
        let _ = writeln!(out, "    {}", describe(entry));
    }
}

/// Whether something accepts connections on the socket at `path`.
fn describe_socket(path: &Path) -> String {
    let probe = match UnixStream::connect(path) {
        Ok(_) => "accepting".to_owned(),
        Err(err) => format!("connect_err={:?}", err.kind()),
    };
    format!("{} ({probe})", path.display())
}

fn describe_spool(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(meta) => format!("{} ({} bytes)", path.display(), meta.len()),
        Err(err) => format!("{} (metadata_err={:?})", path.display(), err.kind()),
    }
}

/// Whether a holder's socket file is there. Unlike a connection, looking doesn't disturb the
/// holder.
pub fn describe_holder_socket(socket: &Path) -> String {
    match fs::symlink_metadata(socket) {
        Ok(_) => format!("path={} exists=true", socket.display()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            format!("path={} exists=false", socket.display())
        }
        Err(err) => format!(
            "path={} exists=unknown ({err}, raw_os_error={:?})",
            socket.display(),
            err.raw_os_error()
        ),
    }
}

/// Whether the process `pid` exists, and what the OS says of it if it does.
pub fn describe_pid(pid: Option<u32>) -> String {
    let Some(pid) = pid else {
        return "pid=none".to_owned();
    };
    let Ok(raw_pid) = libc::pid_t::try_from(pid) else {
        return format!("pid={pid} (out of pid_t range)");
    };
    // SAFETY: `kill` takes no pointers, and signal 0 only checks whether the process exists.
    if unsafe { libc::kill(raw_pid, 0) } == 0 {
        return format!("pid={pid} exists=true (kill(0)=0, {})", process_status(pid));
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::ESRCH) => format!("pid={pid} exists=false (ESRCH)"),
        Some(libc::EPERM) => {
            format!("pid={pid} exists=true (EPERM, {})", process_status(pid))
        }
        other => {
            format!("pid={pid} exists=unknown (kill(0) failed: {err}, raw_os_error={other:?})")
        }
    }
}

/// The start of the process's `/proc/<pid>/stat`: its pid, name, state and parent.
#[cfg(target_os = "linux")]
fn process_status(pid: u32) -> String {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(err) => return format!("stat_err={:?}", err.kind()),
    };
    // The name is in parentheses, and may itself hold spaces and parentheses.
    let Some((name, rest)) = stat.rsplit_once(')') else {
        return format!("stat={stat:?}");
    };
    let fields: Vec<&str> = rest.split_whitespace().take(2).collect();
    format!("stat={:?}", format!("{name}) {}", fields.join(" ")))
}

/// The process's pid, parent, state and name, from `ps`.
#[cfg(not(target_os = "linux"))]
fn process_status(pid: u32) -> String {
    let ps = std::process::Command::new("ps")
        .args(["-o", "pid=,ppid=,stat=,comm=", "-p", &pid.to_string()])
        .output()
        .ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "unavailable".to_owned());
    format!("ps={ps:?}")
}

/// Whether anything is at `path`.
pub fn describe_path_presence(path: &Path) -> String {
    match path.try_exists() {
        Ok(true) => "present".to_owned(),
        Ok(false) => "absent".to_owned(),
        Err(error) => format!("unknown ({error})"),
    }
}
