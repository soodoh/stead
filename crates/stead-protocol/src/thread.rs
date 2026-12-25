//! What Steady tells clients about a Thread, apart from its
//! [Thread log](crate::thread_log).

use serde::{Deserialize, Serialize};

use crate::project::ProjectId;
use crate::string_id::string_id;
use crate::thread_log::{ItemId, ThreadId};

string_id!(
    /// The id of a Run: one execution of a Workflow.
    RunId
);

/// A Thread's metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Thread {
    /// The Thread's id.
    pub id: ThreadId,
    /// The Project this Thread belongs to, if its directory is in one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    /// The directory its Harness runs in, an absolute path on the Environment.
    pub cwd: String,
    /// Its title, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// What it is doing.
    pub state: ThreadState,
    /// The slug of the Harness profile it runs under. A running Turn goes on under the profile it
    /// started with.
    pub profile: String,
    /// The Harness's name for the model, or `None` for the one the Harness uses by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The Harness's name for how much effort the model makes, or `None` for what the Harness
    /// uses by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// What its agent may do without asking.
    pub access_level: AccessLevel,
    /// Whether it is in plan mode, where the agent proposes a plan instead of making changes.
    pub plan_mode: bool,
    /// What it was started from, unless the user started it by itself.
    // Boxed because few Threads have one, and every response has room for a Thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Box<ThreadParent>>,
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

/// How much an agent may do without asking.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum AccessLevel {
    /// It asks before it edits files or runs commands.
    Supervised,
    /// It edits files without asking, and asks before it runs commands.
    AutoAcceptEdits,
    /// The Harness decides which actions need an approval.
    Auto,
    /// It never asks.
    FullAccess,
}

/// What a Thread was started from.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ThreadParent {
    /// It is a Fork.
    Fork {
        /// The Thread it was forked from.
        thread_id: ThreadId,
        /// The item in that Thread it was forked at.
        item_id: ItemId,
    },
    /// It is a Delegated thread.
    Delegated {
        /// The Thread that started it.
        thread_id: ThreadId,
    },
    /// A Workflow started it.
    Step {
        /// The Run.
        run_id: RunId,
        /// The name of the Step in that Run.
        step: String,
    },
}

/// What a Thread runs on: its Harness profile and the options of it. A field that is `None`
/// leaves the choice to Steady for a new Thread, and as it is for one there is already.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ThreadOptions {
    /// The slug of a Harness profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The Harness's name for a model, at most [`MAX_OPTION_LEN`] long. An empty one leaves the
    /// model to the Harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The Harness's name for an effort level, as for the `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// What the agent may do without asking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_level: Option<AccessLevel>,
    /// Whether the Thread is in plan mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_mode: Option<bool>,
}

/// The longest name of a model or an effort level, in bytes of UTF-8: 1 KiB.
pub const MAX_OPTION_LEN: usize = 1024;
