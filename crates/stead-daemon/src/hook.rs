//! `steady hook`: hands one hook's payload, from stdin, to the holder of the Harness that
//! ran it, which queues it for Steady (ADR 0007).
//!
//! It talks only to the holder, so it works while Steady is restarting or stopped. The
//! payload travels as one link frame, unchanged.
//!
//! A Harness reads what its hooks print, and some take exit code 2 as "block this", so this
//! prints nothing on stdout and never exits with 2.

use std::fmt;
use std::io::{self, Read};
use std::path::PathBuf;

use stead_holder::client::{ClientError, LinkClient};
use stead_holder::paths::SOCKET_ENV;
use stead_holder::spool::MAX_LINK_FRAME_LEN;

/// Why `steady hook` failed. The holder didn't say it queued the payload, though after a
/// timeout it still may.
#[derive(Debug)]
pub enum HookError {
    /// The environment names no holder socket, so no holder ran this.
    NoHolder,
    /// Reading the payload failed.
    Stdin(io::Error),
    /// The holder didn't queue the payload.
    Holder(ClientError),
}

impl fmt::Display for HookError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoHolder => write!(f, "{SOCKET_ENV} is not set, so there is no holder"),
            Self::Stdin(error) => write!(f, "cannot read the payload from stdin: {error}"),
            Self::Holder(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for HookError {}

/// Reads the payload from stdin and returns once the holder has queued it.
pub fn run() -> Result<(), HookError> {
    let socket = std::env::var_os(SOCKET_ENV)
        .filter(|socket| !socket.is_empty())
        .map(PathBuf::from)
        .ok_or(HookError::NoHolder)?;
    let mut payload = Vec::new();
    // One byte past the limit is enough for the client to refuse the payload.
    io::stdin()
        .take(MAX_LINK_FRAME_LEN as u64 + 1)
        .read_to_end(&mut payload)
        .map_err(HookError::Stdin)?;
    LinkClient::connect(socket)
        .and_then(|mut holder| holder.send(&payload))
        .map_err(HookError::Holder)
}
