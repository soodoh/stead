//! Reading from a TCP connection for a limited time, and closing one without losing what was sent.

use std::io::{self, ErrorKind, Read};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

/// How long Steady waits for a client to close a connection that is done with.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// Says that nothing more comes, and waits for the client to close its side, but not for long.
///
/// A connection that is closed while there is something to read is reset, which takes back what
/// the client hasn't read yet.
pub(crate) fn finish(stream: &TcpStream) {
    // Each step fails only when the client is gone, or takes too long.
    let _ = stream.shutdown(Shutdown::Write);
    let deadline = Instant::now() + CLOSE_TIMEOUT;
    let mut buf = [0; 16 * 1024];
    while matches!(read_before(deadline, stream, &mut buf), Ok(1..)) {}
}

/// Reads what there is, and fails when nothing comes before `deadline`.
pub(crate) fn read_before(
    deadline: Instant,
    mut stream: &TcpStream,
    buf: &mut [u8],
) -> io::Result<usize> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        match stream.set_read_timeout(Some(left)) {
            // macOS says so once both sides are closed. There can still be something to read, and
            // no read waits then.
            Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {}
            result => result?,
        }
        match stream.read(buf) {
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}
