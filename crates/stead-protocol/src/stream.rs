//! Streams: what a client subscribes to, the cursors it resumes from, and the frames a
//! subscription delivers.
//!
//! There is one subscription mechanism. The client sends a
//! [`subscribe`](crate::request::RequestBody::Subscribe) request with a [`SubscriptionId`]
//! it picks and the [`Stream`] it wants, and the server answers `subscribed`. Every frame
//! the subscription then delivers carries that id, and a binary stream frame reuses it as
//! its stream id. An [`unsubscribe`](crate::request::RequestBody::Unsubscribe) request ends
//! it.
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
//!   cursor, then one [`ThreadLogSnapshotEnd`] carrying that cursor;
//! - then a [`ThreadLogEntry`] for each live entry.
//!
//! The client keeps a snapshot's chunks aside until its end frame, then replaces everything
//! it held for the subscription with their items and commits the end frame's cursor. It
//! [folds](crate::thread_log::fold) each entry into its items and commits the entry's
//! cursor with them. A snapshot can arrive at any point, not only first, for example when
//! Steady's database is restored and the epoch changes.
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

use serde::{Deserialize, Serialize};

use crate::Ulid;
use crate::environment_index::{IndexChange, IndexRecord};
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
/// Later work adds Terminals, so matches outside this crate need a wildcard arm.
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
    },
    /// The Environment index.
    EnvironmentIndex {
        /// Where the client stopped, or `None` for a snapshot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<Cursor>,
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
