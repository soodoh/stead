//! The Unix socket listener. It admits only connections from Steady's own user, and drops
//! any other before a byte of the protocol handshake is sent.

use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

/// Binds the listener at `path`, removing a stale socket file first.
///
/// Call this only while holding the single-instance lock: the lock is what says no other
/// Steady is listening on the old file.
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    UnixListener::bind(path)
}

/// What Steady does with a connection the listener admitted.
pub trait ConnectionHandler {
    /// Takes over an admitted connection, and says whether to accept more.
    fn handle(&mut self, stream: UnixStream) -> ControlFlow<()>;
}

/// Accepts connections until `handler` breaks, passes it those whose peer's effective uid
/// is `own_uid`, and closes the rest at once. It fails only if accepting fails for good.
pub fn serve(
    listener: &UnixListener,
    own_uid: u32,
    handler: &mut impl ConnectionHandler,
) -> io::Result<()> {
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if is_transient(&error) => {
                tracing::warn!(%error, "accept failed");
                // Out of descriptors or memory would otherwise spin.
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            Err(error) => return Err(error),
        };
        if let Some(stream) = admit(stream, own_uid)
            && handler.handle(stream).is_break()
        {
            return Ok(());
        }
    }
}

/// Errors from `accept` that concern one connection, or a passing shortage, rather than
/// the listener.
fn is_transient(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted | io::ErrorKind::WouldBlock
    ) || matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM | libc::EPROTO)
    )
}

/// Returns the stream when its peer runs as `own_uid`. Otherwise it shuts the stream down
/// and returns `None`, so the peer reads end of file before any handshake.
pub fn admit(stream: UnixStream, own_uid: u32) -> Option<UnixStream> {
    match peer_uid(&stream) {
        Ok(uid) if uid == own_uid => Some(stream),
        Ok(uid) => {
            tracing::warn!(peer_uid = uid, "refused a connection from another user");
            let _ = stream.shutdown(std::net::Shutdown::Both);
            None
        }
        Err(error) => {
            tracing::warn!(%error, "refused a connection whose user is unknown");
            let _ = stream.shutdown(std::net::Shutdown::Both);
            None
        }
    }
}

/// The effective uid of the process on the other end of `stream`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for writes, and `len` is `cred`'s size.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

/// The effective uid of the process on the other end of `stream`.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    // SAFETY: `uid` and `gid` are valid for writes.
    let result = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::effective_uid;
    use std::io::Read;

    #[test]
    fn the_peer_is_this_user() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert_eq!(peer_uid(&a).unwrap(), effective_uid());
    }

    #[test]
    fn a_peer_of_this_user_is_admitted() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(admit(a, effective_uid()).is_some());
    }

    #[test]
    fn a_peer_of_another_user_is_closed_before_anything_is_sent() {
        let (a, mut b) = UnixStream::pair().unwrap();
        assert!(admit(a, effective_uid().wrapping_add(1)).is_none());
        let mut buf = [0; 1];
        assert_eq!(b.read(&mut buf).unwrap(), 0);
    }

    #[test]
    fn bind_replaces_a_stale_socket_file() {
        let path = std::env::temp_dir().join(format!("steady-bind-{}.sock", std::process::id()));
        drop(UnixListener::bind(&path).unwrap());
        assert!(UnixStream::connect(&path).is_err());
        let listener = bind(&path).unwrap();
        let _client = UnixStream::connect(&path).unwrap();
        listener.accept().unwrap();
        fs::remove_file(path).unwrap();
    }
}
