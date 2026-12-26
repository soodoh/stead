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
//! # What every reader has to get right
//!
//! Harnesses store more than one plain conversation, and each of these cases has been read
//! wrongly before. `tests/session_checks` checks what holds for any session. Register a new
//! reader in the `READERS` list of `tests/readers.rs`, which runs those checks on its pinned
//! sessions and fails while a reader is missing. The tests of each reader should also call them
//! on handwritten sessions, and cover each case below that the reader's Harness can write.
//! Where the machine has a home for that Harness, run `examples/session_check.rs` on it, and turn
//! each quirk it finds into a made-up test case.
//!
//! ## Turns
//!
//! A Turn lasts until the Harness stops and waits for the user. A message starts it, or the
//! Harness itself. Turns never overlap, and only a Turn that is open can finish. A Subagent has no Turns: events
//! with a scope never include one.
//!
//! - **A Harness that continues by itself** is still in the same Turn. It may get a nudge to go
//!   on, a stop hook that blocks, or an output token limit. What looks like the last answer in
//!   the storage doesn't end the Turn when such a continuation follows it. Work that starts
//!   after the Harness had stopped, such as when Background work ends and wakes it, is a new
//!   Turn, even without a message from the user.
//! - **A process that died in the middle of a Turn** leaves it without an end. The next prompt
//!   starts a Turn of its own, and the old one finishes before it, as
//!   [`Interrupted`](crate::TurnOutcome::Interrupted) or, where the Harness recorded that an
//!   error ended it, [`Failed`](crate::TurnOutcome::Failed). As the last one of a session, the
//!   Turn stays open, because the Harness may still be working on it.
//! - **A message sent while the Harness was working** joins the open Turn. It must not be taken
//!   for the prompt after a process that died. Its anchor is the one the adapter gives it on the
//!   wire, also where the storage names its record differently, and
//!   [`read`](SessionReader::read) and [`has_grown`](GrowthCheck::has_grown) accept that anchor.
//! - **A shell command the user ran outside a Turn** starts no Turn and leaves none open. The
//!   next prompt starts its own.
//!
//! ## Messages the Harness wrote
//!
//! A [`UserMessage`](crate::EventKind::UserMessage) is what the user sent, once and as they wrote
//! it. Harnesses also store text of their own in the user's place: nudges, hook output, reminders,
//! summaries, editor context. Such text is left out or becomes a
//! [`Notice`](crate::EventKind::Notice), and it neither starts nor ends a Turn by itself. Where
//! the Harness has its own rule for which messages to show as the user's, follow that rule rather
//! than a list of known texts. In a Subagent's conversation, the task it was given counts as the
//! user's message.
//!
//! ## Anchors
//!
//! - Events come in the order of the records their anchors name. An event that a later record
//!   reveals, such as the end of a Turn, goes with the record whose anchor it has.
//! - So reading after the anchor of any event gives exactly the events after the last one with
//!   that anchor, and reading after the last event's anchor gives nothing. A catch-up that goes on
//!   from there imports nothing twice.
//! - An anchor names one record for good. Where a Harness uses its ids again after a rewind, the
//!   reader has to make them distinct. An anchor that the session no longer holds is
//!   [`AnchorNotFound`](ReaderError::AnchorNotFound), never another record.
//!
//! ## Forks, rewinds and compactions
//!
//! - A session reads as the conversation it holds now. What a rewind took back is left
//!   out, also when a compaction came in between. What a compaction summarized stays.
//! - A forked session's read starts with what it inherited. [`ForkOrigin::at`] is the last item
//!   the Fork really kept. That can come before the point where the user forked, when the original
//!   was still working. It comes from the Fork's own records, because the original may have been
//!   rewound since. Reading the Fork after it gives only the Fork's own items.
//!
//! ## Subagents
//!
//! Each Subagent's conversation comes back from exactly one of the sessions that
//! [`discover`](SessionReader::discover) lists:
//!
//! - **It is listed as a session of its own**, with a [`ParentLink`]. Then that session returns
//!   the conversation, with the link's scope on every event of the Subagent. The parent's read
//!   holds only its [`SubagentStarted`](crate::EventKind::SubagentStarted) and
//!   [`SubagentFinished`](crate::EventKind::SubagentFinished), which name the same scope. A caller
//!   that wants the whole conversation reads both, each from its own last anchor.
//! - **It is not listed.** Then the parent's read holds the conversation, with the Subagent's
//!   scope.
//!
//! The same goes for a Subagent that another Subagent started. Only a Fork repeats the
//! conversations it inherited.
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
    /// anchor, and `after` leaves all of them out. The [module docs](self) say how the cases
    /// that Harnesses store differently have to read.
    fn read(
        &self,
        session: &NativeSessionId,
        after: Option<&Anchor>,
    ) -> Result<Vec<SessionEvent>, ReaderError>;

    /// Lists every session in the home for Migration.
    ///
    /// A session that can't be read is listed with [`DiscoveredSession::flagged`] set, so it
    /// doesn't hide the others. A Subagent that is listed here is left out of its parent's
    /// [`read`](Self::read).
    fn discover(&self) -> Result<Vec<DiscoveredSession>, ReaderError>;
}

/// A [`SessionReader`] that can cheaply tell whether a session has grown.
pub trait GrowthCheck: SessionReader {
    /// Returns whether `session` holds anything after the record that `after` names, which is
    /// whether [`read`](SessionReader::read) returns any event from there. A reader whose answer
    /// can differ from that documents when. Both may leave out records that add nothing to the
    /// conversation, such as a new title, until something follows them.
    ///
    /// Steady asks before every Turn, so while nothing was added this must cost much less than a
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
    /// The session that started this one as a Subagent, or as a helper that carries on after
    /// it, such as Copilot's `rem-agent`.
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

/// Links a Subagent's or a helper's session to the session that started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentLink {
    /// The parent's native session id.
    pub session_id: NativeSessionId,
    /// The scope the Subagent has in the parent session, where the Harness records it. A
    /// helper has none.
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
    /// A version of the Harness that the reader doesn't support wrote it, or a part of it.
    Unsupported {
        /// What tells that, and which versions the reader supports.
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
            Self::Unsupported { detail } => {
                write!(f, "the version that wrote it isn't supported: {detail}")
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

impl ReaderError {
    pub(crate) fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }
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
