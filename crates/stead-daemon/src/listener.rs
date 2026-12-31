//! The Unix socket listener. It admits only connections from Steady's own user, and drops
//! any other before a byte of the protocol handshake is sent.

use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

use crate::stop::Shutdown;
use crate::upgrade::Upgrader;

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

/// Goes on listening at `path` through `listener`, which the Steady before this one in the same
/// process bound. When that isn't what a client finds at `path`, it is closed, and there is
/// no listener.
pub fn adopt(listener: OwnedFd, path: &Path) -> Option<UnixListener> {
    let listener = UnixListener::from(listener);
    let address = listener.local_addr().ok()?;
    (address.as_pathname() == Some(path) && path.exists()).then_some(listener)
}

/// What Steady does with a connection the listener admitted.
pub trait ConnectionHandler {
    /// Takes over an admitted connection, and says whether to accept more.
    fn handle(&mut self, stream: UnixStream) -> ControlFlow<()>;
}

/// Accepts connections until `handler` breaks or `shutdown` is requested, passes it those whose
/// peer's effective uid is `own_uid`, and closes the rest at once. It fails only if accepting
/// fails for good.
///
/// While `upgrader` has an upgrade under way it accepts nothing, so that connections wait for
/// the next Steady.
pub fn serve(
    listener: &UnixListener,
    upgrader: &Upgrader,
    shutdown: &Shutdown,
    own_uid: u32,
    handler: &mut impl ConnectionHandler,
) -> io::Result<()> {
    // Accepting must not block, because it holds off upgrades.
    listener.set_nonblocking(true)?;
    loop {
        if shutdown.is_stopping() {
            return Ok(());
        }
        if !wait_for_connection(listener, shutdown)? {
            return Ok(());
        }
        let accepted = {
            let _accepting = upgrader.hold_off();
            if shutdown.is_stopping() {
                return Ok(());
            }
            listener.accept()
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(error) if is_transient(&error) => {
                if shutdown.is_stopping() {
                    return Ok(());
                }
                tracing::warn!(%error, "accept failed");
                // Out of descriptors or memory would otherwise spin.
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            Err(error) => return Err(error),
        };
        // On macOS a connection starts out as its listener is.
        if let Err(error) = stream.set_nonblocking(false) {
            tracing::warn!(%error, "dropped a connection that can't be made to block");
            continue;
        }
        if let Some(stream) = admit(stream, own_uid)
            && handler.handle(stream).is_break()
        {
            return Ok(());
        }
    }
}

/// Waits until `listener` has a connection to accept (`Ok(true)`), or `shutdown` wakes it
/// (`Ok(false)`), or an error occurs.
fn wait_for_connection(listener: &UnixListener, shutdown: &Shutdown) -> io::Result<bool> {
    let mut polls = [
        libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: shutdown.wake_fd(),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    loop {
        if shutdown.is_stopping() {
            return Ok(false);
        }
        // SAFETY: `polls` is an array of two valid pollfds.
        if unsafe { libc::poll(polls.as_mut_ptr(), 2, -1) } != -1 {
            if shutdown.is_stopping() {
                return Ok(false);
            }
            if polls[0].revents != 0 {
                return Ok(true);
            }
            continue;
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// Errors from `accept` that concern one connection, or a passing shortage, rather than
/// the listener.
pub(crate) fn is_transient(error: &io::Error) -> bool {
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
    Ok(peer_credentials(stream)?.uid)
}

/// The pid of the process that opened the other end of `stream`.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn peer_pid(stream: &UnixStream) -> io::Result<libc::pid_t> {
    Ok(peer_credentials(stream)?.pid)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn peer_credentials(stream: &UnixStream) -> io::Result<libc::ucred> {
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
    Ok(cred)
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

/// The pid of the process that opened the other end of `stream`.
#[cfg(target_vendor = "apple")]
pub fn peer_pid(stream: &UnixStream) -> io::Result<libc::pid_t> {
    let mut pid: libc::pid_t = 0;
    let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: `pid` and `len` are valid for writes, and `len` is `pid`'s size.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut len,
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid)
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

    #[test]
    fn an_adopted_listener_keeps_the_connections_that_were_waiting() {
        let path = std::env::temp_dir().join(format!("steady-adopt-{}.sock", std::process::id()));
        let first = bind(&path).unwrap();
        let mut waiting = UnixStream::connect(&path).unwrap();
        let adopted = adopt(first.into(), &path).unwrap();
        let (accepted, _) = adopted.accept().unwrap();
        drop(accepted);
        assert_eq!(waiting.read(&mut [0; 1]).unwrap(), 0);

        // Clients can't find it any more.
        fs::remove_file(&path).unwrap();
        assert!(adopt(adopted.into(), &path).is_none());
    }
}
