//! The program that Terminal tests resize and type into. It is never shipped.
//!
//! It prints its terminal's size as `<rows> <columns>`, as `stty size` does, when it starts and
//! after each resize. It prints `ready` once it can take input and resizes, echoes each complete
//! line as `in:<line>`, and exits when its input ends.
//!
//! It stands in for a shell script that traps `WINCH` and calls `read`: a shell can lose the
//! part of a line it has read when the signal interrupts it.

use std::io::{self, BufRead, Write};
use std::{mem, ptr, thread};

fn main() -> io::Result<()> {
    // Before the size is read, so that no resize after that goes unnoticed.
    let resizes = block_resizes()?;
    print_size()?;
    thread::spawn(move || {
        let mut signal = 0;
        // SAFETY: sigwait reads the set and writes `signal`.
        while unsafe { libc::sigwait(&resizes, &mut signal) } == 0 {
            print_size().expect("the terminal has a size");
        }
    });
    writeln!(io::stdout(), "ready")?;

    let mut input = io::stdin().lock();
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? > 0 {
        // The last line of the input may be incomplete.
        if let Some(line) = line.strip_suffix(b"\n") {
            io::stdout().write_all(&[b"in:", line, b"\n"].concat())?;
        }
        line.clear();
    }
    Ok(())
}

/// Blocks `SIGWINCH` in this thread and the threads it starts, so that it never interrupts a
/// read, and returns the set to wait for it with.
fn block_resizes() -> io::Result<libc::sigset_t> {
    extern "C" fn handle(_: libc::c_int) {}

    // SAFETY: all zeroes is a valid `sigaction` and `sigset_t`. The calls read and write only
    // these, and the handler does nothing.
    unsafe {
        // The handler never runs. It is there because macOS discards an ignored signal, as
        // `SIGWINCH` is by default, even while it is blocked.
        let mut action: libc::sigaction = mem::zeroed();
        action.sa_sigaction = handle as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut action.sa_mask);
        if libc::sigaction(libc::SIGWINCH, &action, ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut resizes: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&mut resizes);
        libc::sigaddset(&mut resizes, libc::SIGWINCH);
        match libc::pthread_sigmask(libc::SIG_BLOCK, &resizes, ptr::null_mut()) {
            0 => Ok(resizes),
            error => Err(io::Error::from_raw_os_error(error)),
        }
    }
}

fn print_size() -> io::Result<()> {
    // SAFETY: all zeroes is a valid `winsize`, and the ioctl only writes it.
    let size = unsafe {
        let mut size: libc::winsize = mem::zeroed();
        if libc::ioctl(libc::STDIN_FILENO, libc::TIOCGWINSZ as _, &mut size) != 0 {
            return Err(io::Error::last_os_error());
        }
        size
    };
    writeln!(io::stdout(), "{} {}", size.ws_row, size.ws_col)
}
