//! Streams: what a client subscribes to, the cursors it resumes from, and the frames a
//! subscription delivers.
//!
//! There is one subscription mechanism. The client sends a
//! [`subscribe`](crate::request::RequestBody::Subscribe) request with a [`SubscriptionId`]
//! it picks and the [`Stream`] it wants, and the server answers `subscribed`, or
//! `terminal_attached` for a Terminal. Every frame the subscription then delivers carries
//! that id, and a binary stream frame reuses it as its stream id. An
//! [`unsubscribe`](crate::request::RequestBody::Unsubscribe) request ends it.
//!
//! A stream that can resume does so from a [`Cursor`]. The server resumes with the events
//! after the cursor, then live events. It sends a snapshot instead when the client sends no
//! cursor, the cursor's epoch isn't the stream's, the cursor's seq is ahead of the stream's
//! head, or the seq is older than what the stream still holds.
//!
//! # The Thread log stream
//!
//! A [`Stream::ThreadLog`] subscription delivers, in order:
//!
//! - when it resumes, a [`ThreadLogEntry`] for each entry after the cursor, up to the head;
//! - when it can't, a snapshot: zero or more [`ThreadLogSnapshotChunk`]s, whose items
//!   together are the [fold](crate::thread_log::fold) of the log up to the snapshot's
//!   cursor, or the last of them for a [tail window](#tail-windows), then one
//!   [`ThreadLogSnapshotEnd`] carrying that cursor;
//! - then a [`ThreadLogEntry`] for each live entry.
//!
//! The client keeps a snapshot's chunks aside until its end frame, then replaces everything
//! it held for the subscription with their items and commits the end frame's cursor. It
//! [folds](crate::thread_log::fold) each entry into its items and commits the entry's
//! cursor with them. A snapshot can arrive at any point, not only first, for example when
//! Steady's database is restored and the epoch changes.
//!
//! A client that reads slowly misses nothing. The server [stops
//! queueing](crate::server#backpressure) for it, and later carries on from the last cursor it
//! sent, or with a snapshot if that can no longer resume.
//!
//! An item or entry that is too large for one frame arrives [cut
//! short](crate::thread_log::limit), and an entry keeps its cursor, so the stream never has a
//! gap.
//!
//! ## Tail windows
//!
//! A subscription with a `tail` gets snapshots of only the last `tail` items, so a long
//! Thread opens quickly. Every entry still reaches the client: new items join the end of its
//! window, and [`fold`](crate::thread_log::fold) ignores the patches to items before it.
//!
//! A [`thread_log_page`](crate::request::RequestBody::ThreadLogPage) request gets the items
//! just before one the client holds, folded up to the last entry, or snapshot end, that the
//! subscription was sent before the answer. So when the answer arrives, the page is exactly as
//! far along as the items the client holds: it puts the page before them and carries on
//! folding, and no patch to an item is lost or applied twice. Only an unknown patch to an item
//! that the client didn't hold when it arrived leaves it without the placeholder. A page that was asked for before a snapshot
//! arrived and is answered after it may not join on to the new items, so the client drops it.
//!
//! # The Environment index stream
//!
//! A [`Stream::EnvironmentIndex`] subscription delivers the
//! [Environment index](crate::environment_index) the same way:
//!
//! - when it resumes, an [`EnvironmentIndexChange`] for each change after the cursor, up to
//!   the head;
//! - when it can't, a snapshot: zero or more [`EnvironmentIndexSnapshotChunk`]s, whose
//!   records together are the whole index at the snapshot's cursor, then one
//!   [`EnvironmentIndexSnapshotEnd`] carrying that cursor;
//! - then an [`EnvironmentIndexChange`] for each live change.
//!
//! One seq covers every record, whatever its kind. Unlike a Thread log, the index doesn't
//! keep its changes for good: a client that missed one at least
//! [`INDEX_RETENTION`](crate::environment_index::INDEX_RETENTION) old gets a snapshot.
//!
//! # The Terminal stream
//!
//! A [`Stream::Terminal`] subscription attaches a View to a Terminal. It has no cursor:
//! every attach takes a fresh snapshot. The server answers
//! [`terminal_attached`](crate::request::ResponseBody::TerminalAttached) with the Terminal's
//! size and the snapshot's length, then delivers, in order:
//!
//! - the snapshot, in binary frames that together hold exactly that many bytes, and nothing
//!   else;
//! - then the Terminal's live output, in binary frames, from exactly where the snapshot was
//!   taken.
//!
//! A snapshot is opaque to the protocol: `stead-vt` writes it, and a client's `stead-vt`
//! mirror of the Terminal's size reads it.
//!
//! The client sends the Terminal input in binary frames under the same stream id. The server
//! ignores one for a stream id with no Terminal attached, since the client can send it before
//! it hears that an attach was refused.
//!
//! The View with the latest input, attach or resize sets the Terminal's size, so an attach
//! carries the View's size, and a
//! [`terminal_resize`](crate::request::RequestBody::TerminalResize) request changes it.
//! Whenever the Terminal's own size changes, every attached View gets a [`TerminalResync`]
//! with the new size, followed by a snapshot taken after the resize, then live output from
//! there. The client replaces its mirror with one built from it, so it applies the resize at
//! the same point in the output as the Terminal did.
//!
//! A View whose client reads too slowly gets one too, usually with the size it already had: the
//! server [drops the output](crate::server#backpressure) it couldn't send, and the snapshot
//! takes its place.
//!
//! A resync can arrive at any point after the answer, and replaces whatever came before it. That
//! includes a snapshot of which only some bytes, or none, have arrived: the rest never does.
//!
//! Unsubscribing detaches the View, as does losing the connection. Neither stops the
//! Terminal.

use serde::{Deserialize, Serialize};

use crate::Ulid;
use crate::environment_index::{IndexChange, IndexRecord};
use crate::terminal::{TerminalId, TerminalSize};
use crate::thread_log::{Entry, Item, ThreadId};

/// The id the client picks for a subscription, unique among its subscriptions on this
/// connection. Binary stream frames reuse it as their stream id.
pub type SubscriptionId = u32;

/// A stream's epoch: an opaque id Steady assigns when the stream's storage is created,
/// which changes when that storage is replaced, for example by a database restore. Seqs
/// from two epochs can't be compared.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(transparent)]
pub struct Epoch(pub Ulid);

/// A position in a stream: everything up to and including `seq`, in `epoch`.
///
/// Seq 0 is the position before the first event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Cursor {
    /// The stream storage's epoch.
    pub epoch: Epoch,
    /// The seq of the last event applied.
    pub seq: u64,
}

/// What a client subscribes to.
///
/// Later work may add more, so matches outside this crate need a wildcard arm.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Stream {
    /// A Thread's log.
    ThreadLog {
        /// The Thread.
        thread_id: ThreadId,
        /// Where the client stopped, or `None` for a snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<Cursor>,
        /// How many of the last items each snapshot holds, or `None` for all of them. A
        /// subscription that resumes gets every entry after its cursor all the same. See
        /// [tail windows](self#tail-windows).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tail: Option<u32>,
    },
    /// The Environment index.
    EnvironmentIndex {
        /// Where the client stopped, or `None` for a snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<Cursor>,
    },
    /// A View of a Terminal. See [the Terminal stream](self#the-terminal-stream).
    Terminal {
        /// The Terminal.
        terminal_id: TerminalId,
        /// The View's size.
        size: TerminalSize,
    },
    /// A stream of a kind this build doesn't know. It still decodes, so the server can
    /// answer it with [`ErrorCode::UnknownStream`](crate::request::ErrorCode::UnknownStream)
    /// instead of closing the connection.
    #[serde(other)]
    Unsupported,
}

/// One chunk of a Thread log snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ThreadLogSnapshotChunk {
    /// The subscription it belongs to.
    pub subscription_id: SubscriptionId,
    /// The next items, in order.
    pub items: Vec<Item>,
}

/// The end of a Thread log snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ThreadLogSnapshotEnd {
    /// The subscription it belongs to.
    pub subscription_id: SubscriptionId,
    /// The cursor of the last entry the snapshot's items fold in.
    pub cursor: Cursor,
}

/// One Thread log entry, delivered when a subscription resumes or as it happens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ThreadLogEntry {
    /// The subscription it belongs to.
    pub subscription_id: SubscriptionId,
    /// The entry's cursor: the log's epoch and the entry's seq.
    pub cursor: Cursor,
    /// The entry.
    pub entry: Entry,
}

/// One chunk of an Environment index snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct EnvironmentIndexSnapshotChunk {
    /// The subscription it belongs to.
    pub subscription_id: SubscriptionId,
    /// The next records.
    pub records: Vec<IndexRecord>,
}

/// The end of an Environment index snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct EnvironmentIndexSnapshotEnd {
    /// The subscription it belongs to.
    pub subscription_id: SubscriptionId,
    /// The cursor of the last change the snapshot's records include.
    pub cursor: Cursor,
}

/// One change to the Environment index, delivered when a subscription resumes or as it
/// happens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct EnvironmentIndexChange {
    /// The subscription it belongs to.
    pub subscription_id: SubscriptionId,
    /// The change's cursor: the index's epoch and the change's seq.
    pub cursor: Cursor,
    /// The change.
    pub change: IndexChange,
}

/// The View starts over from a fresh snapshot, whose bytes follow in binary frames. The
/// Terminal's size changed, it was restarted, or output was lost on the way, for example because
/// the client fell behind. The size can be the same as before.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TerminalResync {
    /// The subscription it belongs to.
    pub subscription_id: SubscriptionId,
    /// The Terminal's size, which the snapshot was taken at.
    pub size: TerminalSize,
    /// How many bytes of snapshot follow.
    pub snapshot_len: u64,
}
