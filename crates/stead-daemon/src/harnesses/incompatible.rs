//! Stopping a holder that speaks another protocol version than this Steady, and reading what it
//! spooled. That only happens until M2 ends: from then on the holder protocol changes only
//! additively.
//!
//! Such a holder can't be asked for anything, so its processes are killed. Its spool is read from the
//! file, whose format never changes.

use std::io;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use stead_holder::client::{ClientError, HolderClient};
use stead_holder::protocol::PROTOCOL_VERSION;
use stead_holder::spool::{Seq, Spool, SpoolError, SpooledRecord};

use crate::listener::peer_pid;

/// How long a killed holder may take to let go of its spool.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const RELEASE_POLL: Duration = Duration::from_millis(10);

/// The protocol version of the holder that answered a connection like this, if it isn't Steady's.
pub fn other_version(connected: &Result<HolderClient, ClientError>) -> Option<u32> {
    let version = match connected {
        Ok(client) => client.protocol_version(),
        Err(ClientError::Rejected {
            protocol_version, ..
        }) => *protocol_version,
        Err(_) => return None,
    };
    (version != PROTOCOL_VERSION).then_some(version)
}

/// Kills the holder that listens on `socket`, and the process that it holds. `pid` is the holder's, if
/// it is known. One that has gone already is fine: its pid can be another process's by now.
pub fn stop(socket: &Path, pid: Option<u32>) -> io::Result<()> {
    let Ok(stream) = UnixStream::connect(socket) else {
        return Ok(());
    };
    let holder = match pid {
        Some(pid) => libc::pid_t::try_from(pid).map_err(io::Error::other)?,
        None => peer_pid(&stream)?,
    };
    // Nobody could tell which they were once the holder is gone.
    let held = children(holder)?;
    kill(holder)?;
    for child in held {
        // The holder gave it a process group of its own.
        kill(-child)?;
    }
    Ok(())
}

/// What the holder, which has been [stopped](stop), spooled after `cursor`.
pub fn drain(spool: &Path, cursor: Seq) -> Result<Vec<SpooledRecord>, SpoolError> {
    let until = Instant::now() + RELEASE_TIMEOUT;
    let mut spool = loop {
        match Spool::open(spool) {
            Err(SpoolError::Locked) if Instant::now() < until => thread::sleep(RELEASE_POLL),
            opened => break opened?,
        }
    };
    let cursor = cursor.max(spool.acknowledged());
    spool.read_from(cursor, usize::MAX)
}

/// Kills a process, or the group `-pid`. One that has gone already is fine.
fn kill(pid: libc::pid_t) -> io::Result<()> {
    // SAFETY: kill(2) has no memory effects.
    if unsafe { libc::kill(pid, libc::SIGKILL) } == 0 {
        return Ok(());
    }
    match io::Error::last_os_error() {
        error if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        error => Err(error),
    }
}

/// The processes that `parent` started.
#[cfg(target_os = "linux")]
pub(crate) fn children(parent: libc::pid_t) -> io::Result<Vec<libc::pid_t>> {
    let mut children = Vec::new();
    for entry in std::fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        // `pid (name) state parent ...`, where the name can hold anything.
        let Ok(stat) = std::fs::read(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let stat = String::from_utf8_lossy(&stat);
        let after_name = stat.rsplit_once(')').map_or("", |(_, after)| after);
        let its_parent = after_name.split_ascii_whitespace().nth(1);
        if its_parent.and_then(|it| it.parse().ok()) == Some(parent) {
            children.push(pid);
        }
    }
    Ok(children)
}

/// The processes that `parent` started.
#[cfg(target_os = "macos")]
pub(crate) fn children(parent: libc::pid_t) -> io::Result<Vec<libc::pid_t>> {
    // A holder has one.
    let mut children: [libc::pid_t; 64] = [0; 64];
    let len = std::mem::size_of_val(&children) as libc::c_int;
    // SAFETY: `children` is valid for writes of `len` bytes.
    if unsafe { libc::proc_listchildpids(parent, children.as_mut_ptr().cast(), len) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // What it didn't fill in is still 0.
    Ok(children.into_iter().filter(|&pid| pid > 0).collect())
}
