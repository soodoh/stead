//! Integration test for `stead-size-echo`, run in a pseudo-terminal of its own.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::ptr;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

const PATIENCE: Duration = Duration::from_secs(25);

#[test]
fn a_resize_in_the_middle_of_a_line_loses_none_of_it() {
    let mut pty = Pty::run(env!("CARGO_BIN_EXE_stead-size-echo"), 80, 24);
    pty.wait_for("24 80\r\nready\r\n");

    // Ctrl-D part-way through a line hands the program what is typed so far, so that it holds
    // the start of the line when the resize arrives.
    pty.type_in("the whole \x04");
    pty.wait_until_read("the whole ");

    pty.resize(100, 30);
    pty.wait_for("30 100\r\n");
    pty.type_in("line\n");
    pty.wait_for("in:the whole line\r\n");

    // Ctrl-D at the start of a line ends the input.
    pty.type_in("\x04");
    pty.wait_for_success();
}

/// A program in a pseudo-terminal, which is its controlling one, so that a resize signals it.
struct Pty {
    program: Child,
    controller: File,
    /// The program's end, kept to see what it has yet to read.
    terminal: OwnedFd,
    output: Receiver<Vec<u8>>,
    shown: String,
}

impl Pty {
    fn run(program: &str, columns: u16, rows: u16) -> Self {
        let (mut controller, mut terminal) = (-1, -1);
        let mut size = winsize(columns, rows);
        // SAFETY: openpty writes the two descriptors, reads `size`, and accepts null for the
        // rest. On success both descriptors are open and owned by nothing else.
        let (controller, terminal) = unsafe {
            let opened = libc::openpty(
                &mut controller,
                &mut terminal,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::from_mut(&mut size),
            );
            assert_eq!(opened, 0, "{}", io::Error::last_os_error());
            for end in [controller, terminal] {
                libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            (
                File::from_raw_fd(controller),
                OwnedFd::from_raw_fd(terminal),
            )
        };
        let stdio = || Stdio::from(terminal.try_clone().unwrap());
        let mut command = Command::new(program);
        command.stdin(stdio()).stdout(stdio()).stderr(stdio());
        // SAFETY: setsid is async-signal-safe, this ioctl is a bare system call, and nothing is
        // allocated here.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1
                    || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as _, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let program = command.spawn().expect("the program starts");
        let (sender, output) = mpsc::channel();
        let mut reader = controller.try_clone().unwrap();
        // It reads all the while, because macOS holds up a program's exit until its output is
        // read.
        thread::spawn(move || {
            let mut bytes = [0; 1024];
            while let Ok(read @ 1..) = reader.read(&mut bytes) {
                if sender.send(bytes[..read].to_vec()).is_err() {
                    break;
                }
            }
        });
        Self {
            program,
            controller,
            terminal,
            output,
            shown: String::new(),
        }
    }

    #[track_caller]
    fn wait_for(&mut self, text: &str) {
        let deadline = Instant::now() + PATIENCE;
        while !self.shown.contains(text) {
            let left = deadline.saturating_duration_since(Instant::now());
            let Ok(bytes) = self.output.recv_timeout(left) else {
                panic!("{text:?} never showed: {:?}", self.shown);
            };
            self.shown.push_str(&String::from_utf8_lossy(&bytes));
        }
    }

    fn type_in(&mut self, keys: &str) {
        self.controller.write_all(keys.as_bytes()).unwrap();
    }

    /// Waits until the terminal has echoed `text`, and the program has read it.
    #[track_caller]
    fn wait_until_read(&mut self, text: &str) {
        self.wait_for(text);
        let deadline = Instant::now() + PATIENCE;
        loop {
            let mut unread: libc::c_int = 0;
            // SAFETY: the ioctl only writes `unread`.
            let asked = unsafe {
                libc::ioctl(
                    self.terminal.as_raw_fd(),
                    libc::FIONREAD as _,
                    ptr::from_mut(&mut unread),
                )
            };
            assert_eq!(asked, 0, "{}", io::Error::last_os_error());
            if unread == 0 {
                return;
            }
            assert!(Instant::now() < deadline, "{unread} bytes stay unread");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn resize(&self, columns: u16, rows: u16) {
        let size = winsize(columns, rows);
        // SAFETY: the ioctl only reads `size`.
        let resized = unsafe {
            libc::ioctl(
                self.controller.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                ptr::from_ref(&size),
            )
        };
        assert_eq!(resized, 0, "{}", io::Error::last_os_error());
    }

    #[track_caller]
    fn wait_for_success(&mut self) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.program.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                return;
            }
            assert!(Instant::now() < deadline, "the program never exited");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // It fails only when the program has already exited.
        let _ = self.program.kill();
        let _ = self.program.wait();
    }
}

fn winsize(columns: u16, rows: u16) -> libc::winsize {
    libc::winsize {
        ws_row: rows,
        ws_col: columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}
