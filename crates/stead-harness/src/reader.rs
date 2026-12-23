//! The contract of the session readers, which read Harness sessions from the Harness's own
//! storage.
//!
//! A reader is created for one Harness home. It only ever reads: it never copies or changes a
//! Harness's files, and never keeps the Harness from writing to them. Its calls block on file I/O.
//!
//! - Every reader is a [`SessionReader`], which is all that Migration needs.
//! - The Claude, pi and agy readers are also a [`GrowthCheck`], for finding what another program
//!   added to a Thread's current session.
//!
//! # Example
//!
//! Catching a session up from the last anchor Steady knows:
//!
//! ```
//! use stead_harness::reader::{GrowthCheck, ReaderError, SessionEvent};
//! use stead_harness::{Anchor, NativeSessionId};
//!
//! fn catch_up(
//!     reader: &dyn GrowthCheck,
//!     session: &NativeSessionId,
//!     last: &Anchor,
//! ) -> Result<Vec<SessionEvent>, ReaderError> {
//!     if reader.has_grown(session, last)? {
//!         reader.read(session, Some(last))
//!     } else {
//!         Ok(Vec::new())
//!     }
//! }
//! ```

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::event::{Anchor, Event, NativeSessionId, SubagentScope};
use crate::time::Timestamp;

/// Reads the Harness sessions in one Harness home.
pub trait SessionReader {
    /// Returns what `session` holds after the record that `after` names, in order, or all of it
    /// without an anchor.
    ///
    /// The events are the ones an adapter would emit for the same conversation, with their
    /// anchors and Subagent scopes. Several events can come from one record and share its
    /// anchor, and `after` leaves all of them out.
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError>;

    /// Lists every session in the home for Migration.
    ///
    /// A session that can't be read is listed with [`DiscoveredSession::flagged`] set, so it
    /// doesn't hide the others.
    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError>;
}

/// A [`SessionReader`] that can cheaply tell whether a session has grown.
pub trait GrowthCheck: SessionReader {
    /// Returns whether `session` holds anything after the record that `after` names. A reader
    /// may leave out records that add nothing to the conversation, such as a new title.
    ///
    /// Steady asks before every Turn, so this must cost much less than a
    /// [`read`](SessionReader::read).
    fn has_grown(&self, session: &NativeSessionId, after: &Anchor) -> Result<bool, ReaderError>;
}

/// A Harness event read from storage, with the time the Harness recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionEvent {
    /// When it happened, where the Harness records that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<Timestamp>,
    /// The event.
    pub event: Event,
}

/// What Migration learns about one Harness session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredSession {
    /// The Harness's native session id.
    pub session_id: NativeSessionId,
    /// The directory the session ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// The title the Harness gave it or the user set in the Harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// When the session started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<Timestamp>,
    /// When something was last added to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<Timestamp>,
    /// The session that started this one as a Subagent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ParentLink>,
    /// The session this one was forked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<ForkOrigin>,
    /// Whether a program is writing to the session right now.
    pub being_written: bool,
    /// Why the session's conversation can't be read, or `None` when it can.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flagged: Option<FlagReason>,
}

impl DiscoveredSession {
    /// Creates a record of a readable, idle session about which only the id is known.
    pub fn new(session_id: NativeSessionId) -> Self {
        Self {
            session_id,
            cwd: None,
            title: None,
            created_at: None,
            updated_at: None,
            parent: None,
            fork: None,
            being_written: false,
            flagged: None,
        }
    }
}

/// Links a Subagent's session to the session that started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentLink {
    /// The parent's native session id.
    pub session_id: NativeSessionId,
    /// The scope the Subagent has in the parent session, where the Harness records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<SubagentScope>,
}

/// Where a session was forked from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkOrigin {
    /// The native session id of the session it was forked from.
    pub session_id: NativeSessionId,
    /// The last item of that session the fork kept, where the Harness records it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<Anchor>,
}

/// Why a session's conversation can't be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum FlagReason {
    /// The Harness kept no transcript in a format the reader decodes, such as an agy
    /// conversation without `transcript_full.jsonl`.
    MissingTranscript,
    /// The transcript is there but can't be decoded.
    Undecodable {
        /// What is wrong with it.
        detail: String,
    },
}

impl fmt::Display for FlagReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingTranscript => f.write_str("it has no transcript"),
            Self::Undecodable { detail } => {
                write!(f, "its transcript can't be decoded: {detail}")
            }
        }
    }
}

/// Error returned by a [`SessionReader`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ReaderError {
    /// The home holds no such session.
    SessionNotFound(NativeSessionId),
    /// The session doesn't hold the anchor, for example because its file was truncated.
    AnchorNotFound(Anchor),
    /// The session's conversation can't be read.
    Flagged(FlagReason),
    /// Reading a file failed.
    Io {
        /// The file or directory.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
}

impl fmt::Display for ReaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionNotFound(session) => write!(f, "found no Harness session {session}"),
            Self::AnchorNotFound(anchor) => {
                write!(f, "the Harness session has no item {:?}", anchor.value)
            }
            Self::Flagged(reason) => write!(f, "cannot read the Harness session: {reason}"),
            Self::Io { path, source } => write!(f, "cannot read {}: {source}", path.display()),
        }
    }
}

impl std::error::Error for ReaderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::SessionNotFound(_) | Self::AnchorNotFound(_) | Self::Flagged(_) => None,
        }
    }
}

/// Whether the file at `path` changed less than `within` ago.
pub(crate) fn changed_within(path: &Path, within: Duration) -> bool {
    let modified = fs::metadata(path).and_then(|file| file.modified());
    // A time in the future is a clock that was set back, and counts as just now.
    modified.is_ok_and(|modified| modified.elapsed().unwrap_or_default() < within)
}
