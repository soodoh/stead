//! What Steady tells clients about a Thread, apart from its
//! [Thread log](crate::thread_log).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::Timestamp;
use crate::project::ProjectId;
use crate::string_id::string_id;
use crate::thread_log::{ItemId, StoredAttachment, ThreadId};

/// The Environment index record kind for Threads.
pub const THREAD_RECORD_KIND: &str = "thread";

/// The Environment index record kind for a Thread's [queue](ThreadQueue), keyed by the Thread's
/// id. A Thread with an empty queue has none.
pub const THREAD_QUEUE_RECORD_KIND: &str = "thread_queue";

string_id!(
    /// The id of a Run: one execution of a Workflow.
    RunId
);

string_id!(
    /// A Harness's identifier for one entry of its Background work.
    BackgroundWorkId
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
    /// The values of the [model options](ModelOption) that were chosen, by the options' ids. Steady
    /// asks for standard for a speed that isn't here, and leaves any other option to the Harness. An
    /// option goes when the model no longer offers it. A change that the Harness makes by itself is
    /// added, unless it is to a faster speed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(optional = nullable, as = "Option<BTreeMap<String, ModelOptionValue>>")
    )]
    pub model_options: BTreeMap<String, ModelOptionValue>,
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
/// Later work may add states, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ThreadState {
    /// It is waiting for a message.
    Idle,
    /// A Turn is running, or is about to: Steady has accepted a message that starts one.
    Working,
    /// An approval request or blocking question waits for the user.
    WaitingOnUser,
    /// The Harness reached a usage limit and waits for it to reset.
    WaitingForReset,
    /// The Worktree setup command failed. No Turn starts until the user has it
    /// [retried](crate::request::RequestBody::ThreadSetupRetry) or
    /// [passed over](crate::request::RequestBody::ThreadSetupContinue).
    SetupFailed,
    /// A Turn was interrupted before it finished.
    Interrupted,
}

/// How full the context window of a Thread's own agent is, not a Subagent's, as the Thread's record
/// says. It is what the latest [`context_usage`](crate::thread_log::ItemKind::ContextUsage) item
/// that wasn't rewound says, which can be older than the items that a client holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ContextUsage {
    /// The tokens in the context window.
    pub used_tokens: u64,
    /// The most tokens it can hold, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
}

/// Whether a Thread in [`ThreadState::WaitingForReset`] has a scheduled resume, or ran out of
/// retries after hitting the usage limit again.
///
/// Later work may add variants, so matches outside this crate need a wildcard arm.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum UsageLimitResume {
    /// Steady will try to resume the Thread at `resume_at`.
    Scheduled {
        /// When Steady will next try to resume the Thread.
        resume_at: Timestamp,
        /// Which fixed-interval retry this is (0 for the initial reset-time schedule or a
        /// fresh future reset time, 1..=3 for the 2, 5, and 15 minute retries).
        #[serde(default)]
        retry: u32,
    },
    /// The scheduled resume and all retries were refused by the usage limit. The Thread stays
    /// [`ThreadState::WaitingForReset`] until the user resumes it now, sends a message, or
    /// switches profile.
    Refused,
}

/// The messages to a Thread that Steady holds: those sent while it worked that don't steer its
/// Turn, those sent to queue while its agent waited for the answer to a question, and those that a
/// [Stop](crate::request::RequestBody::ThreadStop) took back unread. They go out in order, one
/// whenever a Turn ends, and survive a restart.
///
/// So a Pending message is in one of these states:
///
/// - **queued:** it is in here;
/// - **sent, but unread:** it is a [`UserMessage`](crate::thread_log::ItemKind::UserMessage) item
///   without a Turn;
/// - **read:** that item has its Turn.
///
/// What waits [from Stead](crate::thread_log::MessageSender::Stead) isn't in here. It goes out after
/// all of these.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ThreadQueue {
    /// The messages, in the order they go out in.
    pub messages: Vec<QueuedMessage>,
    /// Whether they wait although nothing runs, because the Thread was
    /// [stopped](crate::request::RequestBody::ThreadStop), its Harness couldn't be started, or it
    /// reached a usage limit. The next message that is sent sets them going again, once its Turn
    /// has ended.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
    pub held: bool,
}

/// One message in a [`ThreadQueue`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct QueuedMessage {
    /// Its id, which its `user_message` item gets once it is sent.
    pub id: ItemId,
    /// The message text.
    pub text: String,
    /// The files sent with it, in the order that the text refers to them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<Vec<StoredAttachment>>"))]
    pub attachments: Vec<StoredAttachment>,
}

impl QueuedMessage {
    /// A [`QueuedMessage`] with every optional field at its serde default.
    pub fn new(id: ItemId, text: impl Into<String>) -> Self {
        Self {
            id,
            text: text.into(),
            attachments: Vec::new(),
        }
    }
}

/// One thing a Harness keeps running after the Turn that started it moved on or ended.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct BackgroundWork {
    /// Identifies the entry, also to stop it via
    /// [`RequestBody::BackgroundWorkStop`](crate::request::RequestBody::BackgroundWorkStop).
    pub id: BackgroundWorkId,
    /// What sort of work it is.
    pub kind: BackgroundWorkKind,
    /// Short human-readable description.
    pub description: String,
    /// When it started, if the Harness says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<Timestamp>,
}

/// What sort of [`BackgroundWork`] an entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BackgroundWorkKind {
    /// A shell command.
    Command,
    /// Something that watches for events and reports them to the agent.
    Monitor,
    /// A Subagent.
    Subagent,
    /// Any other work.
    Other,
}

/// What is known about a Thread's Background work.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BackgroundWorkReport {
    /// The Harness doesn't say, so something may be running.
    #[default]
    NotReported,
    /// The Harness says what is running.
    Reported {
        /// All of it. Empty means that nothing is running.
        entries: Vec<BackgroundWork>,
    },
}

/// A slash command or skill that a Thread's running Harness advertises.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct HarnessCommand {
    /// Its name, without the leading `/` or `$`.
    pub name: String,
    /// Whether it is a command or a skill.
    pub kind: HarnessCommandKind,
    /// What it does, if the Harness says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// What to type after the name, such as `[instructions]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
}

/// Whether a [`HarnessCommand`] is a command or a skill.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HarnessCommandKind {
    /// A slash command.
    Command,
    /// A skill.
    Skill,
}

/// A switch or choice that a Harness offers for some of its models, such as fast mode. A Thread's
/// Environment index record lists the ones on offer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ModelOption {
    /// The Harness's own id for it, such as `fast`.
    pub id: String,
    /// Its name, to show.
    pub name: String,
    /// What it does, and what it costs if that differs. It can be empty.
    pub description: String,
    /// What sort of option it is. `speed` is one that changes how fast the model runs, and may
    /// change what it costs: find it by this, not by its id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// The values of a choice, in the Harness's order. A switch has none. The first is a speed's
    /// standard one, as `false` is for a switch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<Vec<ModelOptionChoice>>"))]
    pub choices: Vec<ModelOptionChoice>,
    /// The value in force, or `None` while no session has said that the Thread's model has the
    /// option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<ModelOptionValue>,
    /// Why the Harness holds back what was chosen, while it does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held_back: Option<String>,
}

/// One value of a [`ModelOption`] that is a choice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ModelOptionChoice {
    /// The Harness's own id for it.
    pub value: String,
    /// Its name, to show.
    pub name: String,
}

/// The value of a [`ModelOption`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(untagged)]
pub enum ModelOptionValue {
    /// Whether a switch is on.
    Switch(bool),
    /// One of a choice's [values](ModelOptionChoice::value).
    Choice(String),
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
    /// The values of [model options](ModelOption), by the options' ids, at most
    /// [`MAX_MODEL_OPTIONS`]. An option that isn't here stays as it is, and `null` leaves it to the
    /// Harness again. `null` for a speed means standard. An id, and a value that is text, is at most
    /// [`MAX_OPTION_LEN`] long.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[cfg_attr(
        feature = "ts",
        ts(optional = nullable, as = "Option<BTreeMap<String, Option<ModelOptionValue>>>")
    )]
    pub model_options: BTreeMap<String, Option<ModelOptionValue>>,
    /// What the agent may do without asking.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_level: Option<AccessLevel>,
    /// Whether the Thread is in plan mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_mode: Option<bool>,
}

/// Where a new Thread works.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkspaceStrategy {
    /// In the Project's own checkout: in the `cwd` itself, unless that is in a Worktree.
    Checkout,
    /// In a new Worktree of the Project.
    NewWorktree {
        /// The ref it starts from, such as `main`. Without this, it is the default branch of
        /// `origin`, or else what the Project's checkout is on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        /// What to name its branch after. The branch becomes `<prefix>/<slug>-<4 hex digits>`,
        /// with `worktree.branch_prefix`. Without this it is named after the Thread's title, and
        /// `<prefix>/<hex digits>` until the Thread has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    /// In a git worktree of the Project's repository that is there already, whether or not Steady
    /// made it. A Worktree that Steady made may be missing from the disk: Steady makes it again from
    /// its branch.
    ExistingWorktree {
        /// The worktree's directory: an absolute path on the Environment.
        path: String,
    },
}

/// The longest name of a model or an effort level, and the longest id or value of a
/// [`ModelOption`], in bytes of UTF-8: 1 KiB.
pub const MAX_OPTION_LEN: usize = 1024;

/// The most [model options](ModelOption) that a Thread can have chosen.
pub const MAX_MODEL_OPTIONS: usize = 64;
