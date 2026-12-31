//! `holders_list` and `holder_kill`: the holders that Steady knows, and the orphans whose sockets
//! it finds in the runtime directory without knowing them.
//!
//! A holder is found by connecting to its socket, which says what process listens on it, so a
//! process id that was recorded and has been used again since is never signalled.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;

use stead_holder::client::HolderClient;
use stead_holder::paths::{HolderId, HolderPaths};
use stead_holder::protocol::{HolderMessage, Signal};
use stead_holder::spool::{Record, Seq};
use stead_protocol::diagnostics::{HolderInfo, HolderSignal};
use stead_protocol::diagnostics::{HolderKind, HolderOwner, HolderState};
use stead_protocol::request::{ErrorCode, Outcome, RequestError, ResponseBody};

use super::Diagnostics;
use super::processes::{self, Process};
use crate::database::holders::{self, Holder};
use crate::listener::peer_pid;
use crate::paths::Paths;

impl Diagnostics {
    /// The holders that Steady knows, in the order of their ids, and then the orphans. One that
    /// is recorded as ended and that nothing answers for is gone, and isn't among them.
    pub fn holders_list(&self) -> rusqlite::Result<Vec<HolderInfo>> {
        // Before the database: a holder is recorded before it starts, so one that is starting
        // is never taken for an orphan.
        let mut sockets = self.sockets();
        let recorded = self.database.read(holders::all)?;
        let mut listed = Vec::new();
        for holder in recorded {
            sockets.remove(holder.id.as_str());
            let pid = listener_of(&holder.paths.socket);
            if holder.state.is_over() && pid.is_none() {
                continue;
            }
            let child = pid.and_then(|pid| self.listed_child(pid));
            listed.push(info(holder.id.as_str(), Some(&holder), child.as_ref()));
        }
        for (id, socket) in sockets {
            let child = listener_of(&socket).and_then(|pid| self.listed_child(pid));
            listed.push(info(&id, None, child.as_ref()));
        }
        Ok(listed)
    }

    /// Sends `signal` to the process group of the child of the holder `holder_id`. An orphan
    /// holder, which nobody else reads, is also seen to its end once its child has ended.
    pub fn holder_kill(&self, holder_id: &str, signal: HolderSignal) -> rusqlite::Result<Outcome> {
        let unknown = |why: &str| {
            Outcome::Error(RequestError::new(
                ErrorCode::UnknownHolder,
                format!("cannot signal holder {holder_id:?}: {why}"),
            ))
        };
        // It is part of a path.
        let Ok(id) = HolderId::new(holder_id) else {
            return Ok(unknown("there is none with that id"));
        };
        let recorded = self
            .database
            .read(|connection| holders::get(connection, &id))?;
        let socket = match &recorded {
            Some(holder) => holder.paths.socket.clone(),
            None => HolderPaths::from_dirs(&self.paths.runtime, &self.paths.state, &id).socket,
        };
        let Some(pid) = listener_of(&socket) else {
            // An orphan that nothing answers for leaves only its socket.
            if recorded.is_none() && is_stale(&socket) {
                return Ok(sent(fs::remove_file(&socket)));
            }
            return Ok(unknown("there is none with that id"));
        };
        // Steady reads a holder that it still expects something of, which a second connection
        // would put an end to.
        let is_read = recorded.is_some_and(|holder| !holder.state.is_over());
        if !is_read && end_unread(&socket, signal) {
            return Ok(Outcome::Result(ResponseBody::HolderKilled));
        }
        Ok(match self.child(pid) {
            Ok(Some(child)) => sent(send(child.pid, signal)),
            Ok(None) => unknown("its child has ended"),
            Err(error) => sent(Err(error)),
        })
    }

    /// The child of the holder `pid`. Looking for it can start a program.
    fn child(&self, pid: u32) -> io::Result<Option<Process>> {
        let _starting = self.upgrader.hold_off();
        processes::child_of(pid)
    }

    /// The child of the holder `pid`, for a list, which does without it when it can't be found.
    fn listed_child(&self, pid: u32) -> Option<Process> {
        self.child(pid).unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot find a holder's child");
            None
        })
    }

    /// The holder sockets in the runtime directory, by the ids of their holders.
    fn sockets(&self) -> BTreeMap<String, PathBuf> {
        holder_sockets(&self.paths)
    }
}

/// The holder sockets in `paths.runtime/h`, keyed by the ids of their holders.
pub(crate) fn holder_sockets(paths: &Paths) -> BTreeMap<String, PathBuf> {
    let Ok(entries) = fs::read_dir(paths.runtime.join("h")) else {
        return BTreeMap::new();
    };
    entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let name = path.file_name()?.to_str()?.strip_suffix(".sock")?;
            let id = HolderId::new(name).ok()?.as_str().to_owned();
            is_socket(&path).then_some((id, path))
        })
        .collect()
}

pub(crate) fn is_socket(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

/// Whether nothing listens on the socket at `path` any more. Another failure to connect says
/// nothing of that.
fn is_stale(path: &Path) -> bool {
    is_socket(path)
        && UnixStream::connect(path)
            .is_err_and(|error| error.kind() == io::ErrorKind::ConnectionRefused)
}

/// The pid of the holder that listens on `socket`, if one does.
fn listener_of(socket: &Path) -> Option<u32> {
    let stream = UnixStream::connect(socket).ok()?;
    u32::try_from(peer_pid(&stream).ok()?)
        .ok()
        .filter(|&pid| pid > 1)
}

fn info(id: &str, holder: Option<&Holder>, child: Option<&Process>) -> HolderInfo {
    HolderInfo {
        id: id.to_owned(),
        kind: holder.map(|holder| match holder.kind {
            holders::HolderKind::Pipe => HolderKind::Pipe,
            holders::HolderKind::Pty => HolderKind::Pty,
        }),
        owner: holder.map(|holder| match &holder.owner {
            holders::HolderOwner::Thread(thread_id) => HolderOwner::Thread {
                thread_id: thread_id.clone(),
            },
            holders::HolderOwner::Terminal(terminal_id) => HolderOwner::Terminal {
                terminal_id: terminal_id.clone(),
            },
            holders::HolderOwner::OneShot(_) => HolderOwner::OneShot,
        }),
        child_pid: child.map(|child| child.pid),
        command: child.map(|child| child.command.clone()),
        rss_bytes: child.map(|child| child.rss_bytes),
        state: match holder.map(|holder| holder.state) {
            Some(holders::HolderState::Spawning) => HolderState::Spawning,
            Some(holders::HolderState::Running) => HolderState::Running,
            Some(holders::HolderState::Exited) => HolderState::Exited,
            Some(holders::HolderState::Lost) => HolderState::Lost,
            Some(holders::HolderState::Incompatible) => HolderState::Incompatible,
            None => HolderState::Orphan,
        },
    }
}

/// Signals the child of a holder that Steady doesn't read, and reads the holder from then on, so
/// that it ends once its child has. Returns `false` when the holder can't be spoken to.
fn end_unread(socket: &Path, signal: HolderSignal) -> bool {
    let Ok(holder) = HolderClient::connect(socket) else {
        return false;
    };
    let signal = match signal {
        HolderSignal::Interrupt => Signal::Interrupt,
        HolderSignal::Terminate => Signal::Terminate,
        HolderSignal::Kill => Signal::Kill,
        HolderSignal::Hangup => Signal::Hangup,
    };
    if holder.signal(signal).is_err() || holder.read_from(Seq::default()).is_err() {
        return false;
    }
    // The child may take its time, or go on, as after an interrupt, so nothing waits for it here.
    // A later `holder_kill` connects anew, which takes this connection's place.
    thread::Builder::new()
        .name("steady-orphan".to_owned())
        .spawn(move || see_out(holder))
        .is_ok()
}

/// Reads a holder until it closes the connection, which it does once its exit is taken note of.
fn see_out(mut holder: HolderClient) {
    while let Ok(Some(message)) = holder.next_message() {
        let asked = match message {
            HolderMessage::Record(record) if matches!(record.record, Record::Exit { .. }) => {
                holder.acknowledge(record.seq)
            }
            HolderMessage::CursorOutOfRange { acknowledged, .. } => holder.read_from(acknowledged),
            _ => continue,
        };
        if asked.is_err() {
            return;
        }
    }
}

/// Sends `signal` to the process group that `pid` leads, or else to `pid` alone.
fn send(pid: u32, signal: HolderSignal) -> io::Result<()> {
    let pid = libc::pid_t::try_from(pid).map_err(io::Error::other)?;
    let signal = match signal {
        HolderSignal::Interrupt => libc::SIGINT,
        HolderSignal::Terminate => libc::SIGTERM,
        HolderSignal::Kill => libc::SIGKILL,
        HolderSignal::Hangup => libc::SIGHUP,
    };
    // SAFETY: `kill` takes no pointers. `pid` is the child of a holder, so it is above 1.
    if unsafe { libc::kill(-pid, signal) == 0 || libc::kill(pid, signal) == 0 } {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// The outcome of a `holder_kill` that came to `result`.
fn sent(result: io::Result<()>) -> Outcome {
    match result {
        Ok(()) => Outcome::Result(ResponseBody::HolderKilled),
        Err(error) => Outcome::Error(RequestError::new(
            ErrorCode::HolderKillFailed,
            format!("cannot signal the holder's child: {error}"),
        )),
    }
}
