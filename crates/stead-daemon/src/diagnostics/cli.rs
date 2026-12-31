//! `steady doctor`: asks the running Steady for its report, and prints it. It never starts one.

use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use stead_client::{Client, ClientConfig, ClientEvent};
use stead_protocol::diagnostics::DoctorReport;
use stead_protocol::handshake::ClientKind;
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
    for warning in &report.warnings {
        text.push_str(&format!("WARNING: {}\n", warning.message));
    }
    if !report.warnings.is_empty() {
        text.push('\n');
    }
    text.push_str(&report.details());
    text
}
