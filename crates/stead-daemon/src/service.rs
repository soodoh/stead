//! `steady service install|uninstall|status`: user-level service units for systemd (Linux) and
//! launchd (macOS), plus stable symlink-preserving binary resolution and caller environment
//! capture.

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
#[cfg(target_os = "macos")]
use std::thread;
#[cfg(any(target_os = "macos", test))]
use std::time::{Duration, Instant};

use crate::diagnostics::LINGERING_OFF_WARNING;
#[cfg(target_os = "linux")]
use crate::diagnostics::systemd::{has_user_manager, parse_linger};
use crate::paths::{Paths, current_uid};
use crate::profile::find_on_path;
use crate::settings::atomic::{self, Access};
use crate::stop;

/// Systemd user unit name on Linux.
pub const SYSTEMD_UNIT_NAME: &str = "steady.service";

/// Launchd user agent label on macOS.
pub const LAUNCHD_LABEL: &str = "dev.stead.steady";

/// Single-path directory variables recorded in the service unit/plist and absolutized against the
/// caller's working directory when relative.
const SINGLE_PATH_ENV_VARS: &[&str] = &[
    "STEAD_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "XDG_BIN_HOME",
];

/// Colon-separated XDG directory search-path variables recorded verbatim when set.
const LIST_PATH_ENV_VARS: &[&str] = &["XDG_CONFIG_DIRS", "XDG_DATA_DIRS"];

/// Outcome of `steady service install`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallReport {
    /// Path to the written systemd unit or launchd plist.
    pub unit_path: PathBuf,
    /// Stable binary path recorded in the unit or plist.
    pub binary_path: PathBuf,
    /// Warnings to show the user loudly on stderr (for example when systemd lingering is off).
    pub warnings: Vec<String>,
}

/// Outcome of `steady service uninstall`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninstallReport {
    /// Path to the systemd unit or launchd plist.
    pub unit_path: PathBuf,
    /// Whether a unit or plist file existed and was removed.
    pub removed: bool,
}

/// Status reported by `steady service status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceStatus {
    /// Path to the systemd unit or launchd plist.
    pub unit_path: PathBuf,
    /// Whether the unit or plist file is installed on disk.
    pub installed: bool,
    /// Binary path configured inside the installed unit or plist, if parsed.
    pub binary_path: Option<PathBuf>,
    /// Whether `binary_path` currently exists and is executable (following symlinks).
    pub binary_exists: bool,
    /// Service manager state (e.g. `"enabled / active"` or `"loaded"`), when available.
    pub manager_state: Option<String>,
    /// Whether Steady currently accepts connections on its Unix socket.
    pub running: bool,
    /// On Linux with systemd, whether user lingering is enabled (`Some(true)` / `Some(false)`).
    pub lingering: Option<bool>,
}

impl ServiceStatus {
    /// Whether the installed unit points to a missing or non-executable binary.
    pub fn has_missing_binary(&self) -> bool {
        self.installed && !self.binary_exists
    }

    /// Renders a concise human-readable report for `steady service status`.
    pub fn render(&self) -> String {
        let mut out = String::new();
        if self.installed {
            let _ = writeln!(out, "service: installed ({})", self.unit_path.display());
            match &self.binary_path {
                Some(path) if self.binary_exists => {
                    let _ = writeln!(out, "binary: {} (ok)", path.display());
                }
                Some(path) => {
                    let _ = writeln!(out, "binary: {} (missing)", path.display());
                }
                None => {
                    let _ = writeln!(out, "binary: unknown (missing)");
                }
            }
        } else {
            let _ = writeln!(out, "service: not installed ({})", self.unit_path.display());
        }
        if let Some(state) = &self.manager_state {
            let _ = writeln!(out, "manager: {state}");
        }
        let _ = writeln!(out, "running: {}", if self.running { "yes" } else { "no" });
        if let Some(lingering) = self.lingering {
            let _ = writeln!(out, "lingering: {}", if lingering { "on" } else { "off" });
            if !lingering {
                let _ = writeln!(out, "WARNING: {LINGERING_OFF_WARNING}");
            }
        }
        out
    }
}

/// Resolves the stable path by which this `steady` process was invoked, preserving symlinks
/// (unlike [`std::env::current_exe`], which dereferences symlinks via `/proc/self/exe` on Linux).
pub fn resolve_invoked_binary() -> io::Result<PathBuf> {
    let argv0 = env::args_os().next();
    let cwd = env::current_dir()?;
    let path_var = env::var_os("PATH");
    let current_exe = env::current_exe()?;
    Ok(resolve_invoked_binary_from(
        argv0.as_deref(),
        &cwd,
        path_var.as_deref(),
        &current_exe,
    ))
}

/// Pure testable core of [`resolve_invoked_binary`].
///
/// Inspects `argv0` (absolutizing relative paths against `cwd`, or searching `path_var` when
/// `argv0` is a bare command name) without canonicalizing symlinks. Uses the candidate whenever
/// following its symlinks reaches the same `(dev, ino)` file as `current_exe`; otherwise falls
/// back to `current_exe`.
pub fn resolve_invoked_binary_from(
    argv0: Option<&OsStr>,
    cwd: &Path,
    path_var: Option<&OsStr>,
    current_exe: &Path,
) -> PathBuf {
    let exe_id = fs::metadata(current_exe)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()));
    let matches_current = |candidate: &Path| -> bool {
        let Ok(meta) = fs::metadata(candidate) else {
            return false;
        };
        meta.is_file() && (meta.mode() & 0o111 != 0) && exe_id == Some((meta.dev(), meta.ino()))
    };

    if let Some(argv0) = argv0.filter(|arg| !arg.is_empty()) {
        if argv0.as_bytes().contains(&b'/') {
            let raw = Path::new(argv0);
            let joined = if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                cwd.join(raw)
            };
            let cleaned = clean_lexical_preserving_symlinks(&joined);
            if matches_current(&cleaned) {
                return cleaned;
            }
        } else if let Some(path_var) = path_var {
            for dir in env::split_paths(path_var) {
                let dir = if dir.as_os_str().is_empty() {
                    cwd.to_path_buf()
                } else if dir.is_absolute() {
                    dir
                } else {
                    cwd.join(dir)
                };
                let candidate = clean_lexical_preserving_symlinks(&dir.join(argv0));
                if matches_current(&candidate) {
                    return candidate;
                }
            }
        }
    }

    current_exe.to_path_buf()
}

/// Cleans redundant `.` components and collapses `..` only across non-symlink directories,
/// keeping any symlink path components intact.
fn clean_lexical_preserving_symlinks(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)))
                    && fs::symlink_metadata(&out).is_ok_and(|meta| !meta.file_type().is_symlink());
                if can_pop {
                    out.pop();
                } else {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn absolutize(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_relative() {
        clean_lexical_preserving_symlinks(&cwd.join(path))
    } else {
        path.to_path_buf()
    }
}

/// Collects the caller environment variables to record in a systemd unit or launchd plist:
/// `PATH`, `STEAD_HOME`, and any set `XDG_*` directory variables.
pub fn collect_service_env() -> io::Result<BTreeMap<String, String>> {
    let cwd = env::current_dir()?;
    Ok(collect_service_env_from(|name| env::var_os(name), &cwd))
}

/// Pure testable core of [`collect_service_env`].
pub fn collect_service_env_from(
    var: impl Fn(&str) -> Option<OsString>,
    cwd: &Path,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    if let Some(path) = var("PATH").and_then(clean_env_value) {
        env.insert("PATH".to_owned(), path);
    }
    for &name in SINGLE_PATH_ENV_VARS {
        let Some(raw) = var(name).filter(|v| !v.is_empty()) else {
            continue;
        };
        let resolved = absolutize(Path::new(&raw), cwd);
        if let Some(value) = clean_env_value(resolved.into_os_string()) {
            env.insert(name.to_owned(), value);
        }
    }
    for &name in LIST_PATH_ENV_VARS {
        if let Some(value) = var(name).and_then(clean_env_value) {
            env.insert(name.to_owned(), value);
        }
    }
    env
}

/// Rejects NUL, CR, LF, XML 1.0 illegal C0 control characters (`0x01..=0x08`, `0x0B`, `0x0C`,
/// `0x0E..=0x1F`), DEL (`0x7F`), and XML 1.0 non-characters (`U+FFFE`, `U+FFFF`).
fn has_disallowed_control_char(text: &str) -> bool {
    text.chars().any(|ch| {
        matches!(
            ch,
            '\x00'..='\x08' | '\x0A'..='\x1F' | '\x7F' | '\u{FFFE}' | '\u{FFFF}'
        )
    })
}

fn validate_binary_path(binary: &Path) -> Result<&str, String> {
    let text = binary.to_str().ok_or_else(|| {
        format!(
            "binary path is not valid UTF-8 and cannot be written to a service definition: {}",
            binary.display()
        )
    })?;
    if text.is_empty() {
        return Err("binary path cannot be empty".to_owned());
    }
    if has_disallowed_control_char(text) {
        return Err(format!(
            "binary path contains control characters and cannot be written to a service definition: {text:?}"
        ));
    }
    Ok(text)
}

fn validate_env_entry(key: &str, value: &str, for_systemd: bool) -> Result<(), String> {
    let invalid_key = key.is_empty()
        || key.contains('=')
        || has_disallowed_control_char(key)
        || (for_systemd
            && key
                .chars()
                .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\\' | '%')));
    if invalid_key {
        return Err(format!(
            "environment variable name {key:?} cannot be written to a service definition"
        ));
    }
    if has_disallowed_control_char(value) {
        return Err(format!(
            "environment variable {key:?} contains control characters and cannot be written to a service definition"
        ));
    }
    Ok(())
}

fn clean_env_value(value: OsString) -> Option<String> {
    let text = value.into_string().ok()?;
    if text.is_empty() || has_disallowed_control_char(&text) {
        return None;
    }
    Some(text)
}

/// Special executable prefix characters recognized by systemd's `ExecStart=` (`systemd.service(5)`).
const SYSTEMD_EXEC_PREFIXES: &[char] = &['-', '@', '+', '!', ':', '|'];

/// Renders the Linux systemd user unit file (`steady.service`).
pub fn render_systemd_unit(
    binary: &Path,
    env: &BTreeMap<String, String>,
) -> Result<String, String> {
    let binary_str = validate_binary_path(binary)?;
    for (key, value) in env {
        validate_env_entry(key, value, true)?;
    }
    // Prefix with `:` (`EXEC_COMMAND_NO_ENV_EXPAND`) when the executable path contains `$` so
    // systemd preserves both `command->path` and `argv[0]` literally (systemd does not env-expand
    // `command->path`, so doubling `$` to `$$` would exec the wrong path).
    let prefix = if binary_str.contains('$') { ":" } else { "" };
    let exec_start = format!("{prefix}{} serve", escape_systemd_arg(binary_str));
    let mut unit = String::new();
    let _ = writeln!(
        unit,
        "# Managed by `steady service install`. Re-run to refresh PATH and XDG directories."
    );
    let _ = writeln!(unit, "[Unit]");
    let _ = writeln!(unit, "Description=Steady daemon");
    let _ = writeln!(unit);
    let _ = writeln!(unit, "[Service]");
    let _ = writeln!(unit, "Type=simple");
    let _ = writeln!(unit, "ExecStart={exec_start}");
    let _ = writeln!(unit, "WorkingDirectory=/");
    let _ = writeln!(unit, "Restart=on-failure");
    let _ = writeln!(unit, "RestartSec=2");
    let _ = writeln!(unit, "KillMode=process");
    let _ = writeln!(unit, "OOMPolicy=continue");
    for (key, value) in env {
        let _ = writeln!(
            unit,
            "Environment=\"{}={}\"",
            key,
            escape_systemd_quoted(value)
        );
    }
    let _ = writeln!(unit);
    let _ = writeln!(unit, "[Install]");
    let _ = writeln!(unit, "WantedBy=default.target");
    Ok(unit)
}

/// Escapes a single argument for systemd's `ExecStart=` (`%` specifiers, plus quoting when
/// whitespace, shell-like punctuation, or a systemd command prefix is present). `$` is left
/// literal; callers prefix `ExecStart=` with `:` when `$` is present.
fn escape_systemd_arg(arg: &str) -> String {
    let needs_quotes = arg.is_empty()
        || arg
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '\'' | '\\' | ';'))
        || arg.starts_with(SYSTEMD_EXEC_PREFIXES);
    if needs_quotes {
        format!("\"{}\"", escape_systemd_quoted(arg))
    } else {
        arg.replace('%', "%%")
    }
}

/// Escapes a value placed inside `"..."` in `ExecStart=` or `Environment=` (`\`, `"`, and `%`
/// specifiers).
fn escape_systemd_quoted(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '%' => out.push_str("%%"),
            other => out.push(other),
        }
    }
    out
}

/// Parses the executable path (first argument) from `ExecStart=` in a systemd unit file.
pub fn parse_systemd_exec_start(unit: &str) -> Option<PathBuf> {
    let mut in_service = false;
    for raw_line in unit.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_service = line == "[Service]";
            continue;
        }
        if !in_service {
            continue;
        }
        let Some(rest) = line.strip_prefix("ExecStart=") else {
            continue;
        };
        let rest = rest.trim_start();
        if rest.is_empty() {
            continue;
        }
        // Skip optional systemd command prefixes (`-`, `@`, `+`, `!`, `:`, `|`).
        let rest = rest.trim_start_matches(SYSTEMD_EXEC_PREFIXES);
        let arg = parse_systemd_first_arg(rest)?;
        return Some(PathBuf::from(arg));
    }
    None
}

fn parse_systemd_first_arg(input: &str) -> Option<String> {
    let mut chars = input.chars().peekable();
    let mut out = String::new();
    let quoted = matches!(chars.peek(), Some('"'));
    if quoted {
        chars.next();
    }
    while let Some(ch) = chars.next() {
        if quoted {
            match ch {
                '"' => break,
                '\\' => {
                    if let Some(escaped) = chars.next() {
                        out.push(escaped);
                    }
                }
                '%' => {
                    if chars.peek() == Some(&'%') {
                        chars.next();
                    }
                    out.push('%');
                }
                other => out.push(other),
            }
        } else {
            match ch {
                c if c.is_whitespace() => break,
                '%' => {
                    if chars.peek() == Some(&'%') {
                        chars.next();
                    }
                    out.push('%');
                }
                other => out.push(other),
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Renders the macOS launchd user agent plist (`dev.stead.steady.plist`).
pub fn render_launchd_plist(
    binary: &Path,
    env: &BTreeMap<String, String>,
) -> Result<String, String> {
    let binary_str = validate_binary_path(binary)?;
    for (key, value) in env {
        validate_env_entry(key, value, false)?;
    }
    let mut plist = String::new();
    let _ = writeln!(plist, r#"<?xml version="1.0" encoding="UTF-8"?>"#);
    let _ = writeln!(
        plist,
        r#"<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">"#
    );
    let _ = writeln!(plist, r#"<plist version="1.0">"#);
    let _ = writeln!(plist, "<dict>");
    let _ = writeln!(plist, "\t<key>Label</key>");
    let _ = writeln!(plist, "\t<string>{LAUNCHD_LABEL}</string>");
    let _ = writeln!(plist, "\t<key>ProgramArguments</key>");
    let _ = writeln!(plist, "\t<array>");
    let _ = writeln!(plist, "\t\t<string>{}</string>", escape_xml(binary_str));
    let _ = writeln!(plist, "\t\t<string>serve</string>");
    let _ = writeln!(plist, "\t</array>");
    let _ = writeln!(plist, "\t<key>RunAtLoad</key>");
    let _ = writeln!(plist, "\t<true/>");
    let _ = writeln!(plist, "\t<key>KeepAlive</key>");
    let _ = writeln!(plist, "\t<dict>");
    let _ = writeln!(plist, "\t\t<key>SuccessfulExit</key>");
    let _ = writeln!(plist, "\t\t<false/>");
    let _ = writeln!(plist, "\t</dict>");
    let _ = writeln!(plist, "\t<key>AbandonProcessGroup</key>");
    let _ = writeln!(plist, "\t<true/>");
    let _ = writeln!(plist, "\t<key>WorkingDirectory</key>");
    let _ = writeln!(plist, "\t<string>/</string>");
    let _ = writeln!(plist, "\t<key>ProcessType</key>");
    let _ = writeln!(plist, "\t<string>Interactive</string>");
    if !env.is_empty() {
        let _ = writeln!(plist, "\t<key>EnvironmentVariables</key>");
        let _ = writeln!(plist, "\t<dict>");
        for (key, value) in env {
            let _ = writeln!(plist, "\t\t<key>{}</key>", escape_xml(key));
            let _ = writeln!(plist, "\t\t<string>{}</string>", escape_xml(value));
        }
        let _ = writeln!(plist, "\t</dict>");
    }
    let _ = writeln!(plist, "</dict>");
    let _ = writeln!(plist, "</plist>");
    Ok(plist)
}

fn escape_xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

fn unescape_xml(text: &str) -> String {
    text.replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
}

/// Parses the executable path (`ProgramArguments[0]`) from a launchd plist XML file.
pub fn parse_launchd_program(plist: &str) -> Option<PathBuf> {
    let after_key = plist.split_once("<key>ProgramArguments</key>")?.1;
    let after_array = after_key.split_once("<array>")?.1;
    let array_body = after_array.split_once("</array>")?.0;
    let after_start = array_body.split_once("<string>")?.1;
    let value = after_start.split_once("</string>")?.0;
    let unescaped = unescape_xml(value);
    (!unescaped.is_empty()).then(|| PathBuf::from(unescaped))
}

/// Where the user systemd unit lives on Linux.
pub fn systemd_unit_path() -> io::Result<PathBuf> {
    let cwd = env::current_dir()?;
    systemd_unit_path_from(|name| env::var_os(name), &cwd)
}

fn systemd_unit_path_from(
    var: impl Fn(&str) -> Option<OsString>,
    cwd: &Path,
) -> io::Result<PathBuf> {
    let config_dir = if let Some(xdg) = var("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        absolutize(Path::new(&xdg), cwd)
    } else if let Some(home) = var("HOME").filter(|v| !v.is_empty()) {
        absolutize(Path::new(&home), cwd).join(".config")
    } else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "neither XDG_CONFIG_HOME nor HOME is set",
        ));
    };
    Ok(config_dir.join("systemd/user").join(SYSTEMD_UNIT_NAME))
}

/// Where the user launchd agent plist lives on macOS.
pub fn launchd_plist_path() -> io::Result<PathBuf> {
    let cwd = env::current_dir()?;
    launchd_plist_path_from(|name| env::var_os(name), &cwd)
}

fn launchd_plist_path_from(
    var: impl Fn(&str) -> Option<OsString>,
    cwd: &Path,
) -> io::Result<PathBuf> {
    let home = var("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
    Ok(absolutize(Path::new(&home), cwd)
        .join("Library/LaunchAgents")
        .join(format!("{LAUNCHD_LABEL}.plist")))
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && (meta.mode() & 0o111 != 0))
}

fn accepts(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok()
}

/// Installs (or refreshes) the user-level Steady service unit/plist and starts or restarts it.
pub fn install(paths: &Paths, steady: &Path) -> Result<InstallReport, String> {
    platform::install(paths, steady)
}

/// Uninstalls the user-level Steady service unit/plist and stops Steady cleanly without stopping
/// holders. Never writes sudo drop-ins.
pub fn uninstall(paths: &Paths) -> Result<UninstallReport, String> {
    platform::uninstall(paths)
}

/// Reports the status of the user-level Steady service unit/plist, including whether its
/// configured binary is missing.
pub fn status(paths: &Paths) -> Result<ServiceStatus, String> {
    platform::status(paths)
}

#[cfg(target_os = "linux")]
mod platform {
    use super::*;

    const NO_SYSTEMD_MESSAGE: &str = "no systemd user manager is available on this machine; \
         run `steady serve` under your machine's own supervisor instead";

    fn require_systemctl() -> Result<PathBuf, String> {
        if !has_user_manager(|name| env::var_os(name)) {
            return Err(NO_SYSTEMD_MESSAGE.to_owned());
        }
        let path_var = env::var_os("PATH").unwrap_or_default();
        find_on_path("systemctl", &path_var).ok_or_else(|| NO_SYSTEMD_MESSAGE.to_owned())
    }

    fn optional_systemctl() -> Option<PathBuf> {
        if !has_user_manager(|name| env::var_os(name)) {
            return None;
        }
        let path_var = env::var_os("PATH")?;
        find_on_path("systemctl", &path_var)
    }

    fn run_systemctl(systemctl: &Path, args: &[&str]) -> Result<(), String> {
        let output = Command::new(systemctl)
            .arg("--user")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| format!("cannot run systemctl --user {}: {error}", args.join(" ")))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(format!(
            "systemctl --user {} failed ({}): {}",
            args.join(" "),
            output.status,
            stderr
        ))
    }

    fn systemctl_stdout(systemctl: &Path, args: &[&str]) -> Option<String> {
        let output = Command::new(systemctl)
            .arg("--user")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        (!text.is_empty()).then_some(text)
    }

    fn check_lingering() -> Option<bool> {
        if !has_user_manager(|name| env::var_os(name)) {
            return None;
        }
        let path_var = env::var_os("PATH")?;
        let loginctl = find_on_path("loginctl", &path_var)?;
        let output = Command::new(loginctl)
            .args(["show-user", &current_uid().to_string()])
            .args(["--property=Linger", "--value"])
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_linger(&output.stdout)
    }

    pub(super) fn install(paths: &Paths, steady: &Path) -> Result<InstallReport, String> {
        let systemctl = require_systemctl()?;
        let unit_path =
            systemd_unit_path().map_err(|error| format!("cannot find unit path: {error}"))?;
        let service_env = collect_service_env()
            .map_err(|error| format!("cannot collect service environment: {error}"))?;
        let unit = render_systemd_unit(steady, &service_env)?;
        atomic::prepare(&unit_path, unit.as_bytes(), Access::Mode(0o644))
            .and_then(|replacement| replacement.put_in_place())
            .map_err(|error| format!("cannot write {}: {error}", unit_path.display()))?;

        run_systemctl(&systemctl, &["daemon-reload"])?;
        run_systemctl(&systemctl, &["enable", SYSTEMD_UNIT_NAME])?;

        // If a standalone Steady is already holding the lock outside this unit (even mid-startup
        // before binding `steady.sock`), stop it cleanly without stopping holders before starting
        // the systemd service.
        let unit_active = Command::new(&systemctl)
            .args(["--user", "is-active", "--quiet", SYSTEMD_UNIT_NAME])
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !unit_active {
            let _ = stop::stop(paths, false)?;
        }

        run_systemctl(&systemctl, &["restart", SYSTEMD_UNIT_NAME])?;

        let mut warnings = Vec::new();
        if check_lingering() == Some(false) {
            warnings.push(LINGERING_OFF_WARNING.to_owned());
        }
        Ok(InstallReport {
            unit_path,
            binary_path: steady.to_path_buf(),
            warnings,
        })
    }

    pub(super) fn uninstall(paths: &Paths) -> Result<UninstallReport, String> {
        let unit_path =
            systemd_unit_path().map_err(|error| format!("cannot find unit path: {error}"))?;

        // Stop Steady cleanly with `stopped_on_request` while leaving every holder running.
        // Because the unit uses `Restart=on-failure`, a clean exit 0 does not respawn it.
        let _ = stop::stop(paths, false)?;

        if let Some(systemctl) = optional_systemctl() {
            let _ = Command::new(&systemctl)
                .args(["--user", "disable", "--now", SYSTEMD_UNIT_NAME])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        let removed = match fs::remove_file(&unit_path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(format!("cannot remove {}: {error}", unit_path.display()));
            }
        };

        if let Some(systemctl) = optional_systemctl() {
            let _ = Command::new(&systemctl)
                .args(["--user", "daemon-reload"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = Command::new(&systemctl)
                .args(["--user", "reset-failed", SYSTEMD_UNIT_NAME])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }

        Ok(UninstallReport { unit_path, removed })
    }

    pub(super) fn status(paths: &Paths) -> Result<ServiceStatus, String> {
        let unit_path =
            systemd_unit_path().map_err(|error| format!("cannot find unit path: {error}"))?;
        let (installed, binary_path, binary_exists) = match fs::read_to_string(&unit_path) {
            Ok(contents) => {
                let binary = parse_systemd_exec_start(&contents);
                let exists = binary.as_deref().is_some_and(is_executable_file);
                (true, binary, exists)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (false, None, false),
            Err(error) => {
                return Err(format!("cannot read {}: {error}", unit_path.display()));
            }
        };
        let manager_state = optional_systemctl().map(|systemctl| {
            let enabled = systemctl_stdout(&systemctl, &["is-enabled", SYSTEMD_UNIT_NAME])
                .unwrap_or_else(|| "disabled".to_owned());
            let active = systemctl_stdout(&systemctl, &["is-active", SYSTEMD_UNIT_NAME])
                .unwrap_or_else(|| "inactive".to_owned());
            format!("systemd ({enabled}, {active})")
        });
        Ok(ServiceStatus {
            unit_path,
            installed,
            binary_path,
            binary_exists,
            manager_state,
            running: accepts(&paths.socket()),
            lingering: check_lingering(),
        })
    }
}

#[cfg(target_os = "macos")]
const LAUNCHD_BOOTOUT_WAIT: Duration = Duration::from_secs(5);
#[cfg(target_os = "macos")]
const LAUNCHD_POLL_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(target_os = "macos")]
const LAUNCHD_BOOTSTRAP_ATTEMPTS: usize = 15;
#[cfg(target_os = "macos")]
const LAUNCHD_BOOTSTRAP_RETRY_DELAY: Duration = Duration::from_millis(100);

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct LaunchctlResult {
    code: Option<i32>,
    status: String,
    stderr: String,
}

#[cfg(any(target_os = "macos", test))]
impl LaunchctlResult {
    fn success(&self) -> bool {
        self.code == Some(0)
    }

    /// Errors indicating the target launchd domain does not exist or cannot accept `bootstrap`
    /// (for example `gui/<uid>` over headless SSH).
    fn is_domain_unavailable(&self) -> bool {
        if matches!(self.code, Some(113 | 125)) {
            return true;
        }
        let lower = self.stderr.to_ascii_lowercase();
        lower.contains("could not find domain")
            || lower.contains("domain does not support")
            || lower.contains("no such process")
    }

    /// Transient errors `launchd` returns while an asynchronous `bootout` is still finishing.
    fn is_transient_bootstrap_error(&self) -> bool {
        if matches!(self.code, Some(5 | 17 | 36 | 37)) {
            return true;
        }
        let lower = self.stderr.to_ascii_lowercase();
        lower.contains("input/output error")
            || lower.contains("operation now in progress")
            || lower.contains("operation already in progress")
            || lower.contains("service already bootstrapped")
    }

    fn format_error(&self, domain: &str) -> String {
        format!(
            "launchctl bootstrap {domain} failed ({}): {}",
            self.status,
            self.stderr.trim()
        )
    }
}

#[cfg(any(target_os = "macos", test))]
fn bootout_and_wait(
    domains: &[String],
    mut bootout: impl FnMut(&str),
    mut is_loaded: impl FnMut(&str) -> bool,
    timeout: Duration,
    mut sleep: impl FnMut(Duration),
    poll_interval: Duration,
) {
    for domain in domains {
        bootout(domain);
        let deadline = Instant::now() + timeout;
        while is_loaded(domain) {
            if Instant::now() >= deadline {
                break;
            }
            sleep(poll_interval);
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn bootstrap_launchd_agent(
    gui_domain: &str,
    user_domain: &str,
    mut domain_available: impl FnMut(&str) -> bool,
    mut bootstrap: impl FnMut(&str) -> Result<LaunchctlResult, String>,
    mut sleep: impl FnMut(Duration),
    attempts: usize,
    retry_delay: Duration,
) -> Result<(), String> {
    let mut try_domain = |domain: &str| -> Result<Result<(), LaunchctlResult>, String> {
        let mut last = None;
        for attempt in 0..attempts.max(1) {
            let result = bootstrap(domain)?;
            if result.success() {
                return Ok(Ok(()));
            }
            if result.is_domain_unavailable() || !result.is_transient_bootstrap_error() {
                return Ok(Err(result));
            }
            last = Some(result);
            if attempt + 1 < attempts {
                sleep(retry_delay);
            }
        }
        Ok(Err(last.expect("at least one bootstrap attempt runs")))
    };

    if domain_available(gui_domain) {
        match try_domain(gui_domain)? {
            Ok(()) => return Ok(()),
            Err(result) if !result.is_domain_unavailable() => {
                // `gui/<uid>` is available; never silently misplace Steady into `user/<uid>`.
                return Err(result.format_error(gui_domain));
            }
            Err(_) => {}
        }
    }

    match try_domain(user_domain)? {
        Ok(()) => Ok(()),
        Err(result) => Err(result.format_error(user_domain)),
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;

    fn launchctl_binary() -> PathBuf {
        env::var_os("PATH")
            .and_then(|path_var| find_on_path("launchctl", &path_var))
            .unwrap_or_else(|| PathBuf::from("/bin/launchctl"))
    }

    fn domains() -> [String; 2] {
        let uid = current_uid();
        [format!("gui/{uid}"), format!("user/{uid}")]
    }

    fn launchctl_print_ok(launchctl: &Path, target: &str) -> bool {
        Command::new(launchctl)
            .args(["print", target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn bootout(launchctl: &Path) {
        let domains = domains();
        bootout_and_wait(
            &domains,
            |domain| {
                let target = format!("{domain}/{LAUNCHD_LABEL}");
                let _ = Command::new(launchctl)
                    .args(["bootout", &target])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            },
            |domain| launchctl_print_ok(launchctl, &format!("{domain}/{LAUNCHD_LABEL}")),
            LAUNCHD_BOOTOUT_WAIT,
            thread::sleep,
            LAUNCHD_POLL_INTERVAL,
        );
    }

    pub(super) fn install(paths: &Paths, steady: &Path) -> Result<InstallReport, String> {
        let plist_path =
            launchd_plist_path().map_err(|error| format!("cannot find plist path: {error}"))?;
        let service_env = collect_service_env()
            .map_err(|error| format!("cannot collect service environment: {error}"))?;
        let plist = render_launchd_plist(steady, &service_env)?;
        atomic::prepare(&plist_path, plist.as_bytes(), Access::Mode(0o644))
            .and_then(|replacement| replacement.put_in_place())
            .map_err(|error| format!("cannot write {}: {error}", plist_path.display()))?;

        let launchctl = launchctl_binary();
        // Stop any running Steady cleanly without stopping holders before (re-)bootstrapping the
        // launchd agent. `KeepAlive.SuccessfulExit=false` ensures a clean exit 0 won't respawn it.
        let _ = stop::stop(paths, false)?;
        bootout(&launchctl);

        let [gui_domain, user_domain] = domains();
        bootstrap_launchd_agent(
            &gui_domain,
            &user_domain,
            |domain| launchctl_print_ok(&launchctl, domain),
            |domain| {
                let output = Command::new(&launchctl)
                    .arg("bootstrap")
                    .arg(domain)
                    .arg(&plist_path)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|error| format!("cannot run launchctl bootstrap: {error}"))?;
                Ok(LaunchctlResult {
                    code: output.status.code(),
                    status: output.status.to_string(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                })
            },
            thread::sleep,
            LAUNCHD_BOOTSTRAP_ATTEMPTS,
            LAUNCHD_BOOTSTRAP_RETRY_DELAY,
        )?;
        Ok(InstallReport {
            unit_path: plist_path,
            binary_path: steady.to_path_buf(),
            warnings: Vec::new(),
        })
    }

    pub(super) fn uninstall(paths: &Paths) -> Result<UninstallReport, String> {
        let plist_path =
            launchd_plist_path().map_err(|error| format!("cannot find plist path: {error}"))?;

        let _ = stop::stop(paths, false)?;
        bootout(&launchctl_binary());

        let removed = match fs::remove_file(&plist_path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(format!("cannot remove {}: {error}", plist_path.display()));
            }
        };

        Ok(UninstallReport {
            unit_path: plist_path,
            removed,
        })
    }

    pub(super) fn status(paths: &Paths) -> Result<ServiceStatus, String> {
        let plist_path =
            launchd_plist_path().map_err(|error| format!("cannot find plist path: {error}"))?;
        let (installed, binary_path, binary_exists) = match fs::read_to_string(&plist_path) {
            Ok(contents) => {
                let binary = parse_launchd_program(&contents);
                let exists = binary.as_deref().is_some_and(is_executable_file);
                (true, binary, exists)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (false, None, false),
            Err(error) => {
                return Err(format!("cannot read {}: {error}", plist_path.display()));
            }
        };
        let launchctl = launchctl_binary();
        let loaded = domains()
            .into_iter()
            .any(|domain| launchctl_print_ok(&launchctl, &format!("{domain}/{LAUNCHD_LABEL}")));
        let manager_state = Some(format!(
            "launchd ({})",
            if loaded { "loaded" } else { "not loaded" }
        ));
        Ok(ServiceStatus {
            unit_path: plist_path,
            installed,
            binary_path,
            binary_exists,
            manager_state,
            running: accepts(&paths.socket()),
            lingering: None,
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use super::*;

    const UNSUPPORTED_MESSAGE: &str = "service management is only supported on Linux (systemd) \
         and macOS (launchd); run `steady serve` under your machine's own supervisor instead";

    pub(super) fn install(_paths: &Paths, _steady: &Path) -> Result<InstallReport, String> {
        Err(UNSUPPORTED_MESSAGE.to_owned())
    }

    pub(super) fn uninstall(_paths: &Paths) -> Result<UninstallReport, String> {
        Err(UNSUPPORTED_MESSAGE.to_owned())
    }

    pub(super) fn status(_paths: &Paths) -> Result<ServiceStatus, String> {
        Err(UNSUPPORTED_MESSAGE.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn systemd_unit_contains_required_directives_and_round_trips_exec_start() {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_owned(), "/custom/bin:/usr/bin".to_owned());
        env.insert("STEAD_HOME".to_owned(), "/home/u/.stead".to_owned());
        env.insert("XDG_CONFIG_HOME".to_owned(), "/home/u/cfg%1".to_owned());

        let binary = Path::new("/opt/stead/bin/steady");
        let unit = render_systemd_unit(binary, &env).unwrap();
        assert!(
            !unit.contains("After=default.target"),
            "After=default.target with WantedBy=default.target creates a systemd ordering cycle: {unit}"
        );
        assert!(unit.contains("ExecStart=/opt/stead/bin/steady serve\n"));
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("OOMPolicy=continue\n"));
        assert!(unit.contains("KillMode=process\n"));
        assert!(unit.contains("Environment=\"PATH=/custom/bin:/usr/bin\"\n"));
        assert!(unit.contains("Environment=\"STEAD_HOME=/home/u/.stead\"\n"));
        assert!(unit.contains("Environment=\"XDG_CONFIG_HOME=/home/u/cfg%%1\"\n"));
        assert!(unit.contains("WantedBy=default.target\n"));
        assert_eq!(parse_systemd_exec_start(&unit), Some(binary.to_path_buf()));

        // Paths with spaces, quotes, backslashes, percent signs, and `$` use the `:` prefix
        // (`EXEC_COMMAND_NO_ENV_EXPAND`) instead of doubling `$` (which systemd doesn't expand
        // in `command->path`) and round-trip cleanly.
        let tricky = Path::new(r#"/opt/My "Stead" $HOME %1\dir/steady"#);
        let tricky_unit = render_systemd_unit(tricky, &BTreeMap::new()).unwrap();
        assert!(
            tricky_unit
                .contains("ExecStart=:\"/opt/My \\\"Stead\\\" $HOME %%1\\\\dir/steady\" serve\n"),
            "{tricky_unit}"
        );
        assert!(!tricky_unit.contains("$$HOME"), "{tricky_unit}");
        assert_eq!(
            parse_systemd_exec_start(&tricky_unit),
            Some(tricky.to_path_buf())
        );

        let dollar_unquoted = Path::new("/opt/$USER/steady");
        let dollar_unit = render_systemd_unit(dollar_unquoted, &BTreeMap::new()).unwrap();
        assert!(
            dollar_unit.contains("ExecStart=:/opt/$USER/steady serve\n"),
            "{dollar_unit}"
        );
        assert!(!dollar_unit.contains("$$USER"), "{dollar_unit}");
        assert_eq!(
            parse_systemd_exec_start(&dollar_unit),
            Some(dollar_unquoted.to_path_buf())
        );

        // Literal `$$` in a path is preserved verbatim (never collapsed by the parser).
        let literal_double_dollar = Path::new("/opt/$$literal/steady");
        let double_dollar_unit =
            render_systemd_unit(literal_double_dollar, &BTreeMap::new()).unwrap();
        assert!(
            double_dollar_unit.contains("ExecStart=:/opt/$$literal/steady serve\n"),
            "{double_dollar_unit}"
        );
        assert_eq!(
            parse_systemd_exec_start(&double_dollar_unit),
            Some(literal_double_dollar.to_path_buf())
        );

        // `|` prefix character is quoted when part of the path and skipped as an ExecStart prefix.
        let pipe_prefix = Path::new("|pipe/steady");
        let pipe_unit = render_systemd_unit(pipe_prefix, &BTreeMap::new()).unwrap();
        assert!(
            pipe_unit.contains("ExecStart=\"|pipe/steady\" serve\n"),
            "{pipe_unit}"
        );
        assert_eq!(
            parse_systemd_exec_start(&pipe_unit),
            Some(pipe_prefix.to_path_buf())
        );

        let pipe_and_dollar = Path::new("|pipe$var/steady");
        let pipe_dollar_unit = render_systemd_unit(pipe_and_dollar, &BTreeMap::new()).unwrap();
        assert!(
            pipe_dollar_unit.contains("ExecStart=:\"|pipe$var/steady\" serve\n"),
            "{pipe_dollar_unit}"
        );
        assert_eq!(
            parse_systemd_exec_start(&pipe_dollar_unit),
            Some(pipe_and_dollar.to_path_buf())
        );

        assert_eq!(
            parse_systemd_exec_start("[Service]\nExecStart=|/opt/stead/steady serve\n"),
            Some(PathBuf::from("/opt/stead/steady"))
        );
    }

    #[test]
    fn render_service_definitions_reject_non_utf8_and_control_characters() {
        let non_utf8 = Path::new(OsStr::from_bytes(b"/opt/\xff/steady"));
        assert!(render_systemd_unit(non_utf8, &BTreeMap::new()).is_err());
        assert!(render_launchd_plist(non_utf8, &BTreeMap::new()).is_err());

        for bad_path in [
            Path::new(""),
            Path::new("/opt/a\nb/steady"),
            Path::new("/opt/a\rb/steady"),
            Path::new("/opt/a\x01b/steady"),
            Path::new("/opt/a\x0bb/steady"),
            Path::new("/opt/a\x1fb/steady"),
        ] {
            assert!(
                render_systemd_unit(bad_path, &BTreeMap::new()).is_err(),
                "expected systemd error for {bad_path:?}"
            );
            assert!(
                render_launchd_plist(bad_path, &BTreeMap::new()).is_err(),
                "expected launchd error for {bad_path:?}"
            );
        }

        let good_bin = Path::new("/opt/stead/steady");
        for (k, v) in [
            ("PATH", "/bin\nExecStart=/evil"),
            ("PATH", "/bin\r/usr/bin"),
            ("PATH", "/bin\x08/usr/bin"),
            ("BAD=KEY", "/bin"),
            ("BAD\nKEY", "/bin"),
            ("", "/bin"),
        ] {
            let mut env = BTreeMap::new();
            env.insert(k.to_owned(), v.to_owned());
            assert!(
                render_systemd_unit(good_bin, &env).is_err(),
                "expected systemd error for env {k:?}={v:?}"
            );
            assert!(
                render_launchd_plist(good_bin, &env).is_err(),
                "expected launchd error for env {k:?}={v:?}"
            );
        }
    }

    #[test]
    fn launchd_plist_contains_required_keys_and_round_trips_program() {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_owned(), "/opt/homebrew/bin:/usr/bin".to_owned());
        env.insert("STEAD_HOME".to_owned(), "/Users/me/a&b<c>".to_owned());

        let binary = Path::new("/Users/me/bin & tools/steady");
        let plist = render_launchd_plist(binary, &env).unwrap();
        assert!(plist.contains("<string>dev.stead.steady</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>\n\t<true/>"));
        assert!(plist.contains(
            "<key>KeepAlive</key>\n\t<dict>\n\t\t<key>SuccessfulExit</key>\n\t\t<false/>\n\t</dict>"
        ));
        assert!(plist.contains("<key>AbandonProcessGroup</key>\n\t<true/>"));
        assert!(plist.contains("<string>/Users/me/a&amp;b&lt;c&gt;</string>"));
        assert_eq!(parse_launchd_program(&plist), Some(binary.to_path_buf()));
    }

    #[test]
    fn launchd_bootout_waits_for_async_unload_and_bootstrap_retries_gui_without_misplacing() {
        let domains = vec!["gui/501".to_owned(), "user/501".to_owned()];
        let mut polls = 0usize;
        let mut sleeps = 0usize;
        bootout_and_wait(
            &domains,
            |_| {},
            |domain| {
                if domain == "gui/501" {
                    polls += 1;
                    polls <= 2
                } else {
                    false
                }
            },
            Duration::from_secs(1),
            |_| sleeps += 1,
            Duration::from_millis(1),
        );
        assert_eq!(polls, 3);
        assert_eq!(sleeps, 2);

        // Transient `5: Input/output error` on an available `gui/501` retries and stays in `gui/501`.
        let mut calls = Vec::new();
        bootstrap_launchd_agent(
            "gui/501",
            "user/501",
            |domain| domain == "gui/501",
            |domain| {
                calls.push(domain.to_owned());
                if calls.len() < 3 {
                    Ok(LaunchctlResult {
                        code: Some(5),
                        status: "exit status: 5".to_owned(),
                        stderr: "Bootstrap failed: 5: Input/output error".to_owned(),
                    })
                } else {
                    Ok(LaunchctlResult {
                        code: Some(0),
                        status: "exit status: 0".to_owned(),
                        stderr: String::new(),
                    })
                }
            },
            |_| {},
            5,
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(calls, vec!["gui/501", "gui/501", "gui/501"]);

        // Persistent error on available `gui/501` returns Err instead of falling back to `user/501`.
        let mut persistent_calls = Vec::new();
        let err = bootstrap_launchd_agent(
            "gui/501",
            "user/501",
            |domain| domain == "gui/501",
            |domain| {
                persistent_calls.push(domain.to_owned());
                Ok(LaunchctlResult {
                    code: Some(5),
                    status: "exit status: 5".to_owned(),
                    stderr: "Bootstrap failed: 5: Input/output error".to_owned(),
                })
            },
            |_| {},
            3,
            Duration::from_millis(1),
        )
        .unwrap_err();
        assert!(err.contains("gui/501"), "{err}");
        assert_eq!(persistent_calls, vec!["gui/501", "gui/501", "gui/501"]);

        // When `gui/501` is unavailable (headless SSH), falls back to `user/501`.
        let mut headless_calls = Vec::new();
        bootstrap_launchd_agent(
            "gui/501",
            "user/501",
            |_| false,
            |domain| {
                headless_calls.push(domain.to_owned());
                Ok(LaunchctlResult {
                    code: Some(0),
                    status: "exit status: 0".to_owned(),
                    stderr: String::new(),
                })
            },
            |_| {},
            3,
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(headless_calls, vec!["user/501"]);
    }

    #[test]
    fn collect_service_env_records_path_stead_home_and_xdg_dirs_only() {
        let vars: HashMap<&str, &str> = HashMap::from([
            ("PATH", "/custom/bin:/usr/bin"),
            ("STEAD_HOME", "rel-stead"),
            ("XDG_CONFIG_HOME", "rel-cfg"),
            ("XDG_DATA_HOME", "/abs/data"),
            ("XDG_STATE_HOME", ""),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("XDG_DATA_DIRS", "/a:/b"),
            ("XDG_SESSION_ID", "42"),
            ("SHELL", "/bin/zsh"),
        ]);
        let collected = collect_service_env_from(
            |name| vars.get(name).map(OsString::from),
            Path::new("/work"),
        );
        assert_eq!(
            collected.get("PATH").map(String::as_str),
            Some("/custom/bin:/usr/bin")
        );
        assert_eq!(
            collected.get("STEAD_HOME").map(String::as_str),
            Some("/work/rel-stead")
        );
        assert_eq!(
            collected.get("XDG_CONFIG_HOME").map(String::as_str),
            Some("/work/rel-cfg")
        );
        assert_eq!(
            collected.get("XDG_DATA_HOME").map(String::as_str),
            Some("/abs/data")
        );
        assert!(!collected.contains_key("XDG_STATE_HOME"));
        assert_eq!(
            collected.get("XDG_RUNTIME_DIR").map(String::as_str),
            Some("/run/user/1000")
        );
        assert_eq!(
            collected.get("XDG_DATA_DIRS").map(String::as_str),
            Some("/a:/b")
        );
        assert!(!collected.contains_key("XDG_SESSION_ID"));
        assert!(!collected.contains_key("SHELL"));
    }

    #[test]
    fn resolve_invoked_binary_preserves_symlink_from_argv0_and_path() {
        let root = std::env::temp_dir().join(format!("steady-resolve-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let versioned = root.join("releases/v1/steady");
        let stable_dir = root.join("bin");
        let stable = stable_dir.join("steady");
        fs::create_dir_all(versioned.parent().unwrap()).unwrap();
        fs::create_dir_all(&stable_dir).unwrap();
        fs::write(&versioned, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&versioned, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&versioned, &stable).unwrap();

        // Direct symlink invocation via absolute path.
        assert_eq!(
            resolve_invoked_binary_from(Some(stable.as_os_str()), &root, None, &versioned),
            stable
        );

        // Relative symlink invocation.
        assert_eq!(
            resolve_invoked_binary_from(Some(OsStr::new("./bin/steady")), &root, None, &versioned),
            stable
        );

        // Bare name resolved via PATH.
        assert_eq!(
            resolve_invoked_binary_from(
                Some(OsStr::new("steady")),
                &root,
                Some(stable_dir.as_os_str()),
                &versioned
            ),
            stable
        );

        // Unrelated argv0 falls back to current_exe.
        assert_eq!(
            resolve_invoked_binary_from(
                Some(OsStr::new("/nonexistent/steady")),
                &root,
                None,
                &versioned
            ),
            versioned
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unit_and_plist_paths_follow_xdg_and_home() {
        let vars: HashMap<&str, &str> = HashMap::from([
            ("HOME", "/home/alice"),
            ("XDG_CONFIG_HOME", "/custom/config"),
        ]);
        assert_eq!(
            systemd_unit_path_from(|k| vars.get(k).map(OsString::from), Path::new("/")).unwrap(),
            PathBuf::from("/custom/config/systemd/user/steady.service")
        );
        assert_eq!(
            systemd_unit_path_from(
                |k| (k == "HOME").then(|| OsString::from("/home/alice")),
                Path::new("/")
            )
            .unwrap(),
            PathBuf::from("/home/alice/.config/systemd/user/steady.service")
        );
        assert_eq!(
            launchd_plist_path_from(|k| vars.get(k).map(OsString::from), Path::new("/")).unwrap(),
            PathBuf::from("/home/alice/Library/LaunchAgents/dev.stead.steady.plist")
        );
    }
}
