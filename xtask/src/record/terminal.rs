//! A pseudo-terminal for the parts of a Harness that only its interactive UI has.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{ptr, thread};

const ROWS: u16 = 60;
const COLUMNS: u16 = 120;

/// How long a command may take to show what is waited for.
const DEADLINE: Duration = Duration::from_secs(15);

/// How often the screen is looked at.
const INTERVAL: Duration = Duration::from_millis(50);

/// A running command and the terminal that it runs in.
pub struct Terminal {
    child: Child,
    /// The end that a terminal emulator has.
    controller: File,
    screen: Arc<Mutex<vt100::Parser>>,
}

impl Terminal {
    pub fn start(mut command: Command) -> Result<Self, String> {
        let program = command.get_program().to_string_lossy().into_owned();
        let failed = |err: io::Error| format!("{program} in a terminal: {err}");
        let (controller, terminal) = open_pty().map_err(failed)?;
        command
            .stdin(terminal.try_clone().map_err(failed)?)
            .stdout(terminal.try_clone().map_err(failed)?)
            .stderr(terminal);
        // SAFETY: setsid is async-signal-safe, and touches no memory.
        unsafe {
            command.pre_exec(|| {
                // It must not find the terminal that the recording was started in.
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().map_err(failed)?;
        let screen = Arc::new(Mutex::new(vt100::Parser::new(
            ROWS.try_into().expect("not zero"),
            COLUMNS.try_into().expect("not zero"),
            0,
        )));
        let terminal = Self {
            child,
            controller,
            screen,
        };
        let mut output = terminal.controller.try_clone().map_err(failed)?;
        let screen = Arc::clone(&terminal.screen);
        thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(read @ 1..) = output.read(&mut buffer) {
                let mut screen = screen.lock().unwrap_or_else(PoisonError::into_inner);
                screen.process(&buffer[..read]);
            }
        });
        Ok(terminal)
    }

    /// Sends `keys`, as the bytes that a terminal sends for them.
    pub fn press(&mut self, keys: &str) -> Result<(), String> {
        self.controller
            .write_all(keys.as_bytes())
            .map_err(|err| format!("typing {keys:?}: {err}"))
    }

    /// Waits until `shows` holds for the text on the screen, which has `wanted` then.
    pub fn wait_until(&mut self, wanted: &str, shows: impl Fn(&str) -> bool) -> Result<(), String> {
        let deadline = Instant::now() + DEADLINE;
        loop {
            // Looked up before the screen, which is then no older.
            let has_ended = self.has_exited()? || Instant::now() > deadline;
            let screen = self.contents();
            if shows(&screen) {
                return Ok(());
            }
            if has_ended {
                return Err(format!("the terminal never showed {wanted}:\n{screen}"));
            }
            thread::sleep(INTERVAL);
        }
    }

    pub fn wait_for_exit(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + DEADLINE;
        while !self.has_exited()? {
            if Instant::now() > deadline {
                let screen = self.contents();
                return Err(format!("the command never exited:\n{screen}"));
            }
            thread::sleep(INTERVAL);
        }
        Ok(())
    }

    fn has_exited(&mut self) -> Result<bool, String> {
        let status = self.child.try_wait().map_err(|err| err.to_string())?;
        Ok(status.is_some())
    }

    fn contents(&self) -> String {
        let screen = self.screen.lock().unwrap_or_else(PoisonError::into_inner);
        screen.screen().contents()
    }
}

impl Drop for Terminal {
    /// Ends a command left running by an abandoned recording.
    fn drop(&mut self) {
        // It fails only for a command that has already exited.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The emulator's end of a new pseudo-terminal, and the command's.
fn open_pty() -> io::Result<(File, OwnedFd)> {
    let (mut controller, mut terminal) = (-1, -1);
    let mut size = libc::winsize {
        ws_row: ROWS,
        ws_col: COLUMNS,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: openpty writes the two descriptors, reads `size`, and accepts null for the rest.
    // On success both descriptors are open and owned by nothing else.
    unsafe {
        let opened = libc::openpty(
            &mut controller,
            &mut terminal,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::from_mut(&mut size),
        );
        if opened != 0 {
            return Err(io::Error::last_os_error());
        }
        let ends = (
            File::from_raw_fd(controller),
            OwnedFd::from_raw_fd(terminal),
        );
        // Neither may leak into the command, whose own are copies.
        for end in [controller, terminal] {
            if libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC) == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(ends)
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::Terminal;

    #[test]
    fn what_is_typed_reaches_the_command_and_what_it_prints_shows() {
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "printf 'Name? '; read name; echo \"Hello $name.\"; read end",
        ]);
        let mut terminal = Terminal::start(command).unwrap();

        terminal
            .wait_until("a question", |screen| screen.contains("Name?"))
            .unwrap();
        terminal.press("Ann\r").unwrap();
        terminal
            .wait_until("a greeting", |screen| screen.contains("Hello Ann."))
            .unwrap();
        terminal.press("\r").unwrap();
        terminal.wait_for_exit().unwrap();

        let missing = terminal.wait_until("a farewell", |screen| screen.contains("Bye"));
        let error = missing.unwrap_err();
        assert!(
            error.contains("a farewell") && error.contains("Hello Ann."),
            "{error}"
        );
    }
}
