//! Opens web addresses in the user's browser, with the platform's own command.

use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;

use crate::text::is_url;

/// The command that opens an address in the default browser.
const PLATFORM_COMMAND: &str = if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};

/// Opens addresses with a command, which it doesn't wait for.
#[derive(Debug)]
pub struct Opener {
    command: OsString,
    failed: Sender<String>,
    failures: Receiver<String>,
}

impl Default for Opener {
    /// The platform's: `open` on macOS and `xdg-open` elsewhere.
    fn default() -> Self {
        Self::new(PLATFORM_COMMAND)
    }
}

impl Opener {
    /// An opener that runs `command` with the address for its argument.
    pub fn new(command: impl Into<OsString>) -> Self {
        let (failed, failures) = channel();
        Self {
            command: command.into(),
            failed,
            failures,
        }
    }

    /// Starts opening `url`. If the command fails later, [`failure`](Self::failure) says so.
    pub fn open(&self, url: &str) -> io::Result<()> {
        // The command would open files and start programs as well, and pages show what others
        // have written.
        if !is_url(url) {
            let refusal = format!("{url:?} is no web address");
            return Err(io::Error::new(ErrorKind::InvalidInput, refusal));
        }
        let name = self.command.to_string_lossy().into_owned();
        let mut child = Command::new(&self.command)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // In the background of the terminal, a text browser can't take it from the TUI.
            .process_group(0)
            .spawn()
            .map_err(|error| io::Error::new(error.kind(), format!("{name}: {error}")))?;
        let failed = self.failed.clone();
        // Some browsers only return once they are closed.
        thread::spawn(move || {
            let failure = match child.wait() {
                Ok(status) if status.success() => return,
                Ok(status) => format!("{name} ended with {status}"),
                Err(error) => format!("{name}: {error}"),
            };
            // It fails only once `stead` is done.
            let _ = failed.send(failure);
        });
        Ok(())
    }

    /// Why a command that was started has failed, if one has since the last call.
    pub fn failure(&self) -> Option<String> {
        self.failures.try_recv().ok()
    }
}
