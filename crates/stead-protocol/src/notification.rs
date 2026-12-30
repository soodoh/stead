//! Clicks on Steady's notifications, which it passes to one client to show what they were about.
//!
//! A client that can show it says so with [`CLICKS_CAPABILITY`]. A click goes to the local one that
//! the user gave input to last. While none is connected, Steady keeps the last click for a few
//! minutes, for the next one that connects.

use serde::{Deserialize, Serialize};

use crate::thread::RunId;
use crate::thread_log::ThreadId;

/// The [capability flag](crate::handshake::Capabilities) of a client that takes
/// [`NotificationClicked`] frames. A client that shows no Views, such as one `stead` command, leaves
/// it out, so that it can't take a click that it does nothing with.
pub const CLICKS_CAPABILITY: &str = "notification_clicks";

/// What a notification is about. Each object has one notification at a time.
///
/// Later work may add more, so matches outside this crate need a wildcard arm.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum NotificationObject {
    /// A Thread.
    Thread {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// A Run of a Workflow.
    Run {
        /// The Run.
        run_id: RunId,
    },
    /// A Needs you item that belongs to neither, such as a settings error.
    NeedsYou {
        /// The key of the item's Environment index record.
        item_id: String,
    },
    /// An object of a kind that this build doesn't know.
    #[serde(other)]
    Unsupported,
}

/// The user clicked a notification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct NotificationClicked {
    /// What the notification was about.
    pub object: NotificationObject,
    /// The key of the Environment index record of the Needs you item that the notification asked
    /// about, if it was for one. The item may be gone by now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_you_id: Option<String>,
    /// The token by which the client's window may take the focus, as in `XDG_ACTIVATION_TOKEN`, if
    /// the desktop gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_token: Option<String>,
}
