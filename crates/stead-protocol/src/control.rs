//! The control-frame envelope: the JSON messages that aren't stream bytes.

use serde::{Deserialize, Serialize};

use crate::Ulid;
use crate::handshake::{Hello, RejectReason, ServerHello};
use crate::notification::NotificationClicked;
use crate::request::{Request, Response};
use crate::stream::{
    EnvironmentIndexChange, EnvironmentIndexSnapshotChunk, EnvironmentIndexSnapshotEnd,
    TerminalResync, ThreadLogEntry, ThreadLogSnapshotChunk, ThreadLogSnapshotEnd,
};

/// Why Steady is closing a connection cleanly, sent in [`ControlFrame::Close`].
///
/// Later work may add reasons, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CloseReason {
    /// Steady is stopping because the user or service manager asked it to (`steady stop`,
    /// `steady service uninstall`, `SIGTERM`, or `SIGINT`). Clients should not auto-start
    /// Steady on reconnect after receiving this reason.
    StoppedOnRequest,
    /// The Device that this connection authenticated as has been revoked. A client that connects
    /// again as that Device is refused with
    /// [`RejectReason::DeviceRevoked`], but one with another Route, such as SSH, can go on
    /// through that.
    DeviceRevoked,
    /// A close reason this build doesn't know. It still decodes, so a newer Steady can tell
    /// an older client why it closed without causing a protocol error.
    #[serde(other)]
    Unsupported,
}

/// A control frame: one JSON message on the wire.
///
/// Like every enum on the wire, it is internally tagged with a `type` field, and its
/// names are snake_case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlFrame {
    /// The server's first frame, which opens the [handshake](crate::handshake).
    ServerHello(ServerHello),
    /// The client's first frame, its answer to `server_hello`.
    Hello(Hello),
    /// The server accepted the client's `hello`, and the connection is open.
    Welcome {
        /// The new Device's id, after [`Auth::Pair`](crate::handshake::Auth::Pair) only. The
        /// client keeps it, and uses [`Auth::Device`](crate::handshake::Auth::Device) from its next
        /// connection on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device_id: Option<Ulid>,
    },
    /// The server refused the client's `hello`, and closes the connection.
    Rejected {
        /// Why the server refused it.
        reason: RejectReason,
    },
    /// The client asks for something. See [`request`](crate::request).
    Request(Request),
    /// The server answers a `request`.
    Response(Response),
    /// Some of a Thread log snapshot's items. See [`stream`](crate::stream).
    ThreadLogSnapshotChunk(ThreadLogSnapshotChunk),
    /// The end of a Thread log snapshot, with its cursor.
    ThreadLogSnapshotEnd(ThreadLogSnapshotEnd),
    /// One Thread log entry, with its cursor. It is boxed because an entry is much larger
    /// than every other control frame.
    ThreadLogEntry(Box<ThreadLogEntry>),
    /// Some of an Environment index snapshot's records.
    EnvironmentIndexSnapshotChunk(EnvironmentIndexSnapshotChunk),
    /// The end of an Environment index snapshot, with its cursor.
    EnvironmentIndexSnapshotEnd(EnvironmentIndexSnapshotEnd),
    /// One change to the Environment index, with its cursor.
    EnvironmentIndexChange(EnvironmentIndexChange),
    /// A View of a Terminal starts over from a fresh snapshot. See [`stream`](crate::stream).
    TerminalResync(TerminalResync),
    /// The user clicked one of Steady's notifications, and this client is to show what it was
    /// about. See [`notification`](crate::notification).
    NotificationClicked(NotificationClicked),
    /// Sent just before Steady closes a connection cleanly for a machine-readable reason, such as
    /// stopping on request. Clients keep the session alive across the disconnect so they can
    /// reconnect if Steady starts again, while adjusting reconnect policy (for example not
    /// auto-starting Steady after [`CloseReason::StoppedOnRequest`]).
    Close {
        /// Why Steady is closing the connection.
        reason: CloseReason,
    },
    /// Sent just before a peer closes the connection because the other side broke the
    /// protocol, for example with a frame over [`MAX_FRAME_LEN`](crate::codec::MAX_FRAME_LEN).
    /// This is how a length-prefixed connection "closes with a reason"; a WebSocket
    /// transport may also put the reason, truncated, in its close frame.
    ProtocolError {
        /// Why the connection is closing, for people rather than programs.
        reason: String,
    },
}
