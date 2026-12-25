//! `steady hold`: parses holder launch arguments and runs a detached holder process.

use std::fmt;
use std::io::{self, Read};
use std::path::PathBuf;

use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::pipe::{HoldConfig, HoldError, HoldStarted, SpawnSpec, hold_detached};
use stead_holder::protocol::PtySize;

/// Usage text for `steady hold`.
pub const USAGE: &str = "usage:
  steady hold --spec-stdin
  steady hold --id <holder-id> [--cwd <dir>] [--socket <path>] [--spool <path>] [--pty <columns>x<rows>] -- <binary> [args...]";

/// Why `steady hold` failed.
#[derive(Debug)]
pub enum HoldCliError {
    /// The CLI arguments were invalid (exits with code 2).
    Usage(String),
    /// Reading the spec or starting the holder failed (exits with code 1).
    Failed(String),
}

impl HoldCliError {
    /// Process exit code for this error.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Usage(_) => 2,
            Self::Failed(_) => 1,
        }
    }
}

impl fmt::Display for HoldCliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(msg) => write!(f, "{msg}\n{USAGE}"),
            Self::Failed(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for HoldCliError {}

impl From<HoldError> for HoldCliError {
    fn from(err: HoldError) -> Self {
        Self::Failed(err.to_string())
    }
}

/// Parses `steady hold` arguments (excluding the leading `hold`), starts the detached holder,
/// and returns the startup metadata.
///
/// # Safety
///
/// Must only be called from `steady`'s single-threaded entry point before any worker threads
/// are spawned, because [`hold_detached`] forks without `exec`.
pub unsafe fn run(args: &[String]) -> Result<HoldStarted, HoldCliError> {
    let config = parse_config(args, || {
        let mut raw = Vec::new();
        io::stdin()
            .read_to_end(&mut raw)
            .map_err(|err| HoldCliError::Failed(format!("cannot read spec from stdin: {err}")))?;
        Ok(raw)
    })?;
    // SAFETY: Caller guarantees this process is single-threaded.
    Ok(unsafe { hold_detached(&config) }?)
}

fn parse_config(
    args: &[String],
    read_stdin: impl FnOnce() -> Result<Vec<u8>, HoldCliError>,
) -> Result<HoldConfig, HoldCliError> {
    if args.len() == 1 && args[0] == "--spec-stdin" {
        let raw = read_stdin()?;
        return serde_json::from_slice(&raw)
            .map_err(|err| HoldCliError::Failed(format!("invalid hold spec JSON: {err}")));
    }

    let mut id: Option<String> = None;
    let mut cwd: Option<PathBuf> = None;
    let mut socket: Option<PathBuf> = None;
    let mut spool: Option<PathBuf> = None;
    let mut pty: Option<PtySize> = None;
    let mut cmd_start: Option<usize> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--" => {
                cmd_start = Some(i + 1);
                break;
            }
            "--id" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| HoldCliError::Usage("missing value for --id".to_owned()))?;
                id = Some(value.clone());
                i += 2;
            }
            "--cwd" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| HoldCliError::Usage("missing value for --cwd".to_owned()))?;
                cwd = Some(PathBuf::from(value));
                i += 2;
            }
            "--socket" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| HoldCliError::Usage("missing value for --socket".to_owned()))?;
                socket = Some(PathBuf::from(value));
                i += 2;
            }
            "--spool" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| HoldCliError::Usage("missing value for --spool".to_owned()))?;
                spool = Some(PathBuf::from(value));
                i += 2;
            }
            "--pty" => {
                let value = args
                    .get(i + 1)
                    .ok_or_else(|| HoldCliError::Usage("missing value for --pty".to_owned()))?;
                let size = parse_size(value).ok_or_else(|| {
                    HoldCliError::Usage(format!("invalid --pty {value:?}, expected e.g. 80x24"))
                })?;
                pty = Some(size);
                i += 2;
            }
            other => {
                return Err(HoldCliError::Usage(format!(
                    "unexpected argument {other:?}"
                )));
            }
        }
    }

    let id = id.ok_or_else(|| HoldCliError::Usage("missing required --id".to_owned()))?;
    let id =
        HolderId::new(id).map_err(|err| HoldCliError::Usage(format!("invalid --id: {err}")))?;

    let cmd_start = cmd_start.ok_or_else(|| {
        HoldCliError::Usage("missing `-- <binary> [args...]` separator".to_owned())
    })?;
    let Some((binary, child_args)) = args[cmd_start..].split_first() else {
        return Err(HoldCliError::Usage(
            "missing child binary after `--`".to_owned(),
        ));
    };

    let paths = match (socket, spool) {
        (Some(socket), Some(spool)) => HolderPaths::new(socket, spool),
        (socket_override, spool_override) => {
            let mut resolved = HolderPaths::from_env(&id).map_err(|err| {
                HoldCliError::Failed(format!("cannot resolve holder paths: {err}"))
            })?;
            if let Some(socket) = socket_override {
                resolved.socket = socket;
            }
            if let Some(spool) = spool_override {
                resolved.spool = spool;
            }
            resolved
        }
    };

    let cwd = match cwd {
        Some(cwd) => cwd,
        None => std::env::current_dir().map_err(|err| {
            HoldCliError::Failed(format!("cannot determine working directory: {err}"))
        })?,
    };

    let mut spawn = SpawnSpec::new(binary, cwd).args(child_args.iter().cloned());
    spawn.pty = pty;
    Ok(HoldConfig { id, paths, spawn })
}

/// Parses `<columns>x<rows>`.
fn parse_size(text: &str) -> Option<PtySize> {
    let (columns, rows) = text.split_once('x')?;
    PtySize::new(columns.parse().ok()?, rows.parse().ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_cli_flags_and_command() {
        let cfg = parse_config(
            &strings(&[
                "--id",
                "h-42",
                "--cwd",
                "/tmp",
                "--socket",
                "/run/h/h-42.sock",
                "--spool",
                "/state/holders/h-42.spool",
                "--",
                "/bin/sh",
                "-c",
                "echo hi",
            ]),
            || unreachable!(),
        )
        .unwrap();
        assert_eq!(cfg.id.as_str(), "h-42");
        assert_eq!(cfg.paths.socket, PathBuf::from("/run/h/h-42.sock"));
        assert_eq!(cfg.paths.spool, PathBuf::from("/state/holders/h-42.spool"));
        assert_eq!(cfg.spawn.binary, PathBuf::from("/bin/sh"));
        assert_eq!(cfg.spawn.args, ["-c", "echo hi"]);
        assert_eq!(cfg.spawn.cwd, PathBuf::from("/tmp"));
        assert_eq!(cfg.spawn.pty, None);
    }

    #[test]
    fn parses_the_size_of_a_pty() {
        let parse = |size: &str| {
            let args = [
                "--id", "h", "--socket", "/s", "--spool", "/p", "--pty", size,
            ];
            let args = strings(&[&args[..], &["--", "/bin/sh"]].concat());
            parse_config(&args, || unreachable!())
        };
        assert_eq!(parse("132x43").unwrap().spawn.pty, PtySize::new(132, 43));
        for size in ["", "80", "0x24", "80x0", "80x24x1", "80x99999"] {
            assert!(
                matches!(parse(size), Err(HoldCliError::Usage(_))),
                "{size:?}"
            );
        }
    }

    #[test]
    fn parses_spec_stdin() {
        let expected = HoldConfig {
            id: HolderId::new("h-json").unwrap(),
            paths: HolderPaths::new("/r/h/h-json.sock", "/s/holders/h-json.spool"),
            spawn: SpawnSpec::new("/bin/true", "/tmp")
                .env("FOO", "BAR")
                .pty(PtySize::new(80, 24).unwrap())
                .oom_score_adj(500),
        };
        let bytes = serde_json::to_vec(&expected).unwrap();
        let cfg = parse_config(&strings(&["--spec-stdin"]), || Ok(bytes)).unwrap();
        assert_eq!(cfg, expected);
    }

    #[test]
    fn rejects_invalid_arguments() {
        assert!(matches!(
            parse_config(&strings(&[]), || unreachable!()),
            Err(HoldCliError::Usage(_))
        ));
        assert!(matches!(
            parse_config(
                &strings(&["--id", "../bad", "--", "/bin/true"]),
                || unreachable!()
            ),
            Err(HoldCliError::Usage(_))
        ));
        assert!(matches!(
            parse_config(&strings(&["--id", "ok", "--"]), || unreachable!()),
            Err(HoldCliError::Usage(_))
        ));
    }
}
