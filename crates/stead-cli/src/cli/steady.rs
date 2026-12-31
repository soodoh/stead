//! `stead steady restart`: has the running Steady replace itself with another `steady`, in place,
//! and waits for that one. It never starts a Steady.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{self, Path};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use clap::Subcommand;
use serde_json::json;
use stead_client::{Backoff, Client, ClientConfig, ClientEvent, Connection};
use stead_protocol::CloseReason;
use stead_protocol::handshake::{Build, ClientKind, RejectReason};
use stead_protocol::request::{Outcome, RequestBody, ResponseBody};

use super::link::{report_outcome, unexpected_response};
use super::{Cli, ExitStatus, Failure, unknown_environment};
use crate::build;
use crate::connect::{format_build, steady_beside_stead};

/// How long Steady has to restart and answer.
const TIMEOUT: Duration = Duration::from_secs(60);

/// How many builds the request may have to go as while one restart goes on: this `stead`'s, the
/// one Steady has, the one it moves to, and again should a connection drop before Steady has the
/// request.
const BUILDS: usize = 6;

/// Subcommands of `stead steady`.
#[derive(Clone, Debug, PartialEq, Eq, Subcommand)]
pub enum SteadyCommand {
    /// Replace the running Steady with another `steady`, keeping every Harness and Terminal.
    Restart {
        /// The `steady` to run. Without it, the one beside this `stead`. A remote `--env` needs
        /// it, as a path on that Environment.
        #[arg(long, value_name = "STEADY")]
        path: Option<String>,
    },
}

pub(super) fn run(
    command: &SteadyCommand,
    cli: &Cli,
    socket: &Path,
    stdout: &mut impl Write,
) -> Result<ExitStatus, Failure> {
    let SteadyCommand::Restart { path } = command;
    let target = cli.target_environment();
    if !target.is_local() {
        return Err(match path {
            Some(_) => unknown_environment(&target),
            None => Failure::request(format!(
                "`stead steady restart --env {target}` needs --path: a path on this machine means \
                 nothing there"
            )),
        });
    }
    let steady = match path {
        Some(path) => path::absolute(path)
            .map_err(|error| Failure::request(format!("no such path as {path:?}: {error}")))?,
        None => steady_beside_stead().ok_or_else(|| {
            Failure::request("there is no `steady` beside this `stead`; name one with --path")
        })?,
    };
    let steady = steady
        .into_os_string()
        .into_string()
        .map_err(|steady| Failure::request(format!("{} is not valid UTF-8", steady.display())))?;
    if let Err(error) = UnixStream::connect(socket) {
        return Err(Failure::unreachable(format!(
            "Steady isn't running: cannot connect to {}: {error}",
            socket.display()
        )));
    }
    // On this machine, so it can say what it is.
    let target = build_of(&steady);
    let build = restart(socket, steady, target.as_ref())?;
    report_outcome(
        cli,
        stdout,
        &json!({ "build": build }),
        &format!("Steady restarted: {}", format_build(&build)),
    )?;
    Ok(ExitStatus::Ok)
}

/// The build of the `steady` at `path`, if it runs and says.
fn build_of(path: &str) -> Option<Build> {
    let output = Command::new(path)
        .arg("--build")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    serde_json::from_slice(&output.stdout).ok()
}

/// Asks the Steady on `socket` to restart into the `steady` at `path`, of build `target` if it
/// is known, and returns the build of the one that answers afterwards.
fn restart(socket: &Path, path: String, target: Option<&Build>) -> Result<Build, Failure> {
    // One id for every connection, so that Steady restarts once.
    let id = stead_client::new_client_request_id();
    let deadline = Instant::now() + TIMEOUT;
    // Steady refuses a client of another build, and this is how the user moves it off one. So
    // once refused, the request goes as the build that the refusal names.
    let mut build = build::current();
    'builds: for _ in 0..BUILDS {
        let socket = socket.to_owned();
        let config = ClientConfig::local(build.clone(), ClientKind::Stead);
        let client = Client::with_dialer(config, Backoff::default(), move || {
            Connection::unix(UnixStream::connect(&socket)?)
        });
        let body = RequestBody::SteadyRestart { path: path.clone() };
        let sent = client.request_with_client_request_id(body, Some(id));
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(event) = client.events().recv_timeout(left) else {
                return Err(Failure::unreachable(format!(
                    "Steady didn't answer within {} s",
                    TIMEOUT.as_secs()
                )));
            };
            match event {
                ClientEvent::Response {
                    request_id,
                    outcome,
                } if request_id == sent => {
                    return match outcome {
                        Outcome::Result(ResponseBody::SteadyRestarted) => Ok(build),
                        Outcome::Result(_) => Err(unexpected_response()),
                        Outcome::Error(error) => Err(Failure::request(error.message)),
                    };
                }
                ClientEvent::Rejected {
                    reason: RejectReason::BuildMismatch { server_build, .. },
                } => {
                    build = server_build;
                    continue 'builds;
                }
                ClientEvent::Rejected { reason } => return Err(Failure::rejected(reason)),
                ClientEvent::Closed {
                    reason: CloseReason::StoppedOnRequest,
                } => {
                    return Err(Failure::unreachable(
                        "Steady stopped on request instead of restarting",
                    ));
                }
                // It is restarting. A client newer than the Steady it moves to would upgrade it
                // again, and undo that, so this one comes back as that build.
                ClientEvent::Disconnected => {
                    if let Some(target) = target.filter(|target| **target != build) {
                        build = target.clone();
                        continue 'builds;
                    }
                }
                _ => {}
            }
        }
    }
    Err(Failure::request(
        "Steady's build kept changing, so it can't be told whether it restarted",
    ))
}
