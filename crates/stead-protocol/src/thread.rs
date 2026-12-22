//! What Steady tells clients about a Thread, apart from its
//! [Thread log](crate::thread_log).

use serde::{Deserialize, Serialize};

use crate::thread_log::ThreadId;

/// A Thread's metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Thread {
    /// The Thread's id.
    pub id: ThreadId,
    /// The directory its Harness runs in, an absolute path on the Environment.
    pub cwd: String,
    /// Its title, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// What it is doing.
    pub state: ThreadState,
    /// The slug of the Harness profile it runs under.
    pub profile: String,
}

/// What a Thread is doing.
///
/// Later work adds states, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ThreadState {
    /// It is waiting for a message.
    Idle,
    /// A Turn is running, or is about to: Steady has accepted a message that starts one.
    Working,
}
