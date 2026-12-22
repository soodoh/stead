//! Asking a `steady` for its build, which is also how Steady finds out that it runs at all.

use std::fmt;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use stead_protocol::handshake::Build;

/// How long `<target> --build` may take. Steady may be waiting for it with everything else
/// on hold.
const TIMEOUT: Duration = Duration::from_secs(5);
/// How often it is checked for its exit.
const POLL_INTERVAL: Duration = Duration::from_millis(2);
/// How much output is read. A build is far shorter.
const OUTPUT_LIMIT: u64 = 4096;

/// Why a target didn't give its build.
#[derive(Debug)]
pub enum BuildError {
    /// It couldn't be run.
    Run(io::Error),
    /// It took longer than [`TIMEOUT`].
    TimedOut,
    /// It failed.
    Failed(ExitStatus),
    /// What it printed isn't a build.
    NotABuild,
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Run(error) => write!(f, "cannot run it: {error}"),
            Self::TimedOut => write!(f, "`--build` took over {} s", TIMEOUT.as_secs()),
            Self::Failed(status) => write!(f, "`--build` failed: {status}"),
            Self::NotABuild => f.write_str("`--build` printed something other than a build"),
        }
    }
}

/// The build `<target> --build` prints.
pub fn build_of(target: &Path) -> Result<Build, BuildError> {
    let mut child = Command::new(target)
        .arg("--build")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(BuildError::Run)?;
    let deadline = Instant::now() + TIMEOUT;
    let finished = finish(&mut child, deadline);
    if !matches!(finished, Ok((_, _))) {
        // It fails only when the process has already exited.
        let _ = child.kill();
        let _ = child.wait();
    }
    let (output, status) = finished?;
    if !status.success() {
        return Err(BuildError::Failed(status));
    }
    serde_json::from_slice(&output).map_err(|_| BuildError::NotABuild)
}

/// Everything `child` prints and how it exits, if both come before `deadline`.
fn finish(child: &mut Child, deadline: Instant) -> Result<(Vec<u8>, ExitStatus), BuildError> {
    let stdout = child.stdout.take().expect("stdout is piped");
    let (sender, output) = mpsc::channel();
    // On a thread of its own, because something the target started may keep the pipe open.
    thread::Builder::new()
        .name("steady-build".to_owned())
        .spawn(move || {
            let mut output = Vec::new();
            let read = stdout.take(OUTPUT_LIMIT).read_to_end(&mut output);
            let _ = sender.send(read.map(|_| output));
        })
        .map_err(BuildError::Run)?;
    let output = output
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| BuildError::TimedOut)?
        .map_err(BuildError::Run)?;
    loop {
        if let Some(status) = child.try_wait().map_err(BuildError::Run)? {
            return Ok((output, status));
        }
        if Instant::now() >= deadline {
            return Err(BuildError::TimedOut);
        }
        thread::sleep(POLL_INTERVAL);
    }
}
