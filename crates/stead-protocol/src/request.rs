//! The request envelope. Once the handshake is done, the client asks for things with a
//! [`Request`], and the server answers each with a [`Response`] that carries the same `id`
//! and either a result or a typed [`RequestError`]. A request that takes long, such as
//! [`RequestBody::ProjectClone`], can be answered after later ones.
//!
//! [`RequestBody`] and [`ResponseBody`] are the extensible enums: each feature spec adds its
//! own variants, and declares in [`RequestBody::mutates`] whether each new request changes
//! anything.
//!
//! A mutating request carries a `client_request_id`, which the server dedupes by: a repeat
//! within [`DEDUPE_WINDOW`] returns the stored response without applying the request again.
//! So the client can re-send every unanswered request after a reconnect, and each still
//! applies exactly once.

use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::diagnostics::{DoctorReport, HolderInfo, HolderSignal};
use crate::harness::{HarnessInfo, ModelInfo, ModelListError};
use crate::layout::ThreadLayout;
use crate::migration::MigrationReport;
use crate::pairing::{Device, OutstandingPairingCode, PairingCode, PairingCodeRef, PairingLink};
use crate::project::{Project, ProjectId, ProjectTrust, ProjectTrustDecision};
use crate::settings::{SecretText, SettingsEdit, SettingsRevision};
use crate::stream::{Stream, SubscriptionId};
use crate::terminal::{TerminalId, TerminalOpen, TerminalPalette, TerminalSize};
use crate::thread::{BackgroundWork, BackgroundWorkId, Thread, ThreadOptions, WorkspaceStrategy};
use crate::thread_log::{
    ApprovalOptionId, ContentRef, HarnessRequestId, Item, ItemId, Origin, PromptAnswer, RewindId,
    StoredAttachment, SubagentId, ThreadId, TurnId,
};
use crate::usage_report::{UsageReport, UsageReportRequest};
use crate::{Timestamp, Ulid, UuidV7};

/// How long the server remembers the response to a mutating request, for dedupe: 24 hours.
/// A repeat at least this long after the first was answered is applied again.
pub const DEDUPE_WINDOW: Duration = Duration::from_secs(24 * 60 * 60);

/// The longest text a `thread_send` may carry, in bytes of UTF-8: 2 MiB. However much of it
/// JSON escapes, the message then fits in one frame when Steady sends it to a client.
pub const MAX_MESSAGE_LEN: usize = 2 * 1024 * 1024;

/// The largest file an `attachment_upload` may carry: 10 MiB. As base64 it still fits in one frame.
pub const MAX_ATTACHMENT_LEN: usize = 10 * 1024 * 1024;

/// The longest name of an Attachment, in bytes of UTF-8.
pub const MAX_ATTACHMENT_NAME_LEN: usize = 255;

/// The most Attachments that one message or Draft can have.
pub const MAX_MESSAGE_ATTACHMENTS: usize = 100;

/// The longest title a Thread may have, in bytes of UTF-8: 1 KiB.
pub const MAX_TITLE_LEN: usize = 1024;

/// The longest unified diff patch a [`ResponseBody::ThreadDiff`] carries before truncating, in
/// bytes of UTF-8: 4 MiB.
pub const MAX_DIFF_LEN: usize = 4 * 1024 * 1024;

/// Default maximum number of hits returned by [`RequestBody::ThreadSearch`].
pub const DEFAULT_SEARCH_LIMIT: u32 = 50;

/// Hard upper bound on hits returned by [`RequestBody::ThreadSearch`].
pub const MAX_SEARCH_LIMIT: u32 = 200;

/// Default maximum number of matches returned by [`RequestBody::FileSearch`].
pub const DEFAULT_FILE_SEARCH_LIMIT: u32 = 50;

/// Hard upper bound on matches returned by [`RequestBody::FileSearch`].
pub const MAX_FILE_SEARCH_LIMIT: u32 = 200;

/// Default maximum number of directories returned by [`RequestBody::DirectorySuggest`].
pub const DEFAULT_DIRECTORY_SUGGEST_LIMIT: u32 = 50;

/// Hard upper bound on directories returned by [`RequestBody::DirectorySuggest`].
pub const MAX_DIRECTORY_SUGGEST_LIMIT: u32 = 200;

/// A request from the client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Request {
    /// The client's id for this request, unique on this connection. The response carries
    /// it back. Clients keep it below 2^53, so that it is exact as a TypeScript `number`.
    pub id: u64,
    /// The client's id for this request across connections, which the server dedupes by.
    /// A mutating request must carry one, and keeps it when it is re-sent; other requests
    /// leave it out, and the server ignores it if they don't.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_request_id: Option<UuidV7>,
    /// What the client asks for.
    pub body: RequestBody,
}

/// What a [`Request`] asks for.
///
/// Each feature spec adds its own variants, so matches outside this crate need a wildcard
/// arm.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum RequestBody {
    /// Checks that the connection is alive. The server answers [`ResponseBody::Pong`]. Clients
    /// send it when they are otherwise quiet: see [`keepalive`](crate::keepalive).
    Ping,
    /// Subscribes to a [`Stream`] under an id the client picks. The server answers
    /// [`ResponseBody::Subscribed`], or [`ResponseBody::TerminalAttached`] for a Terminal,
    /// then delivers the stream's frames. See [`stream`](crate::stream).
    Subscribe {
        /// The client's id for the subscription, not in use on this connection.
        subscription_id: SubscriptionId,
        /// What to subscribe to.
        stream: Stream,
    },
    /// Ends a subscription. The server answers [`ResponseBody::Unsubscribed`] and delivers
    /// nothing more for it, so the client may reuse its id.
    Unsubscribe {
        /// The subscription to end.
        subscription_id: SubscriptionId,
    },
    /// Asks for the items just before one that a Thread log subscription holds, to load older
    /// ones than its [tail window](crate::stream#tail-windows). The server answers
    /// [`ResponseBody::ThreadLogPage`].
    ThreadLogPage {
        /// The subscription. The page is folded as far as what it has been sent.
        subscription_id: SubscriptionId,
        /// The item to page back from, usually the oldest the client holds.
        before: ItemId,
        /// The most items to return.
        limit: u32,
    },
    /// Changes the size of a View attached to a Terminal, and makes it the View that sets the
    /// Terminal's size. The server answers [`ResponseBody::TerminalResized`]. If the
    /// Terminal's size changes, a [`TerminalResync`](crate::stream::TerminalResync) follows.
    ///
    /// It acts only on this connection's View, which the next connection attaches anew with
    /// its size, so it doesn't count as mutating and is never re-sent.
    TerminalResize {
        /// The View's subscription.
        subscription_id: SubscriptionId,
        /// The View's new size.
        size: TerminalSize,
    },
    /// Tells Steady the colours of this client's outer terminal so PTY holders answer colour and
    /// colour-scheme queries with the palette of the client that had the most recent input.
    /// Steady answers [`ResponseBody::TerminalPaletteSet`].
    ///
    /// It holds for this connection only. The client sends it anew on the next one, so it doesn't
    /// count as mutating.
    TerminalPalette {
        /// The outer terminal's palette.
        palette: TerminalPalette,
    },
    /// Opens a new Terminal on this Environment, either persisted in a Thread's Open items layout
    /// or ephemeral outside Open items. Steady spawns the PTY holder, writes any input file, and
    /// applies the layout placement in one atomic step, answering [`ResponseBody::TerminalOpened`].
    /// Boxed because `TerminalOpen` is larger than other request variants.
    TerminalOpen(Box<TerminalOpen>),
    /// Closes a Terminal (ephemeral or non-ephemeral), sending `SIGHUP` to its process group,
    /// escalating to `SIGKILL` after 5 s, and removing it from Open items and its Thread's
    /// layout. Steady answers [`ResponseBody::TerminalClosed`].
    TerminalClose {
        /// The Terminal to close.
        terminal_id: TerminalId,
    },
    /// Restarts an ended Terminal by re-running its command in its launch working directory in a
    /// fresh PTY holder, keeping the same Terminal id and resyncing any attached Views. Steady
    /// answers [`ResponseBody::TerminalRestarted`].
    TerminalRestart {
        /// The Terminal to restart.
        terminal_id: TerminalId,
    },
    /// Replaces a Thread's Tab and Pane layout document using revision compare-and-swap.
    ///
    /// Steady validates `layout` with [`ThreadLayout::validate`] and enforces
    /// [`ThreadLayout::check_client_edit`] against the stored document so edits cannot add,
    /// remove, or change any Tab that isn't a terminal Tab (moving one is allowed). Steady
    /// answers [`ResponseBody::OpenItemsLayoutEdited`] with the bumped revision, or
    /// [`ResponseBody::OpenItemsLayoutConflict`] carrying the latest stored document when
    /// `base_revision` is stale.
    OpenItemsLayoutEdit {
        /// The Project that owns the Thread.
        project_id: ProjectId,
        /// The Thread whose layout is being edited.
        thread_id: ThreadId,
        /// The layout revision the client started from, for compare-and-swap.
        base_revision: u64,
        /// The new layout document.
        layout: Box<ThreadLayout>,
    },
    /// Creates a Thread with an empty Thread log. Steady answers
    /// [`ResponseBody::ThreadCreated`], and starts no Harness until the Thread is sent a
    /// message.
    ///
    /// One in a new Worktree can take long, because Steady fetches the base ref first. If the
    /// Project has a `worktree.setup_command`, the Thread's first Turn waits for it: see
    /// [`ThreadSetupRetry`](Self::ThreadSetupRetry).
    ThreadCreate {
        /// An absolute path to a directory on the Environment. It says which Project the Thread
        /// is in, and is the directory that its Harness runs in unless `workspace`, or the
        /// settings, choose another one.
        cwd: String,
        /// The Thread's title, if it gets one now: not blank, and at most
        /// [`MAX_TITLE_LEN`] long.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        /// What it runs on. Steady's settings say what it is where this doesn't, and without
        /// them it is the Claude profile at full access.
        // Boxed, as `workspace` is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<Box<ThreadOptions>>,
        /// Where it works. Without this, `threads.default_workspace` decides for a `cwd` in a
        /// Project's own checkout, and a Thread works in any other `cwd` itself.
        // Boxed, so that not every request and frame is as large as one that has it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<Box<WorkspaceStrategy>>,
    },
    /// Runs a Worktree's setup command again after it failed, for a Thread that is
    /// [`SetupFailed`](crate::thread::ThreadState::SetupFailed). Steady answers
    /// [`ResponseBody::ThreadSetupRetried`] before the command has started. The messages that the
    /// Thread was sent go on waiting for it.
    ThreadSetupRetry {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Has a Thread that is [`SetupFailed`](crate::thread::ThreadState::SetupFailed) go on without
    /// its Worktree's setup command. Every other Thread in the Worktree goes on too. Steady
    /// answers [`ResponseBody::ThreadSetupContinued`].
    ThreadSetupContinue {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Resumes a Thread that is [`WaitingForReset`](crate::thread::ThreadState::WaitingForReset)
    /// right away, cancelling any scheduled resume or retries. Never retried automatically if the
    /// usage limit hits again. Steady answers [`ResponseBody::ThreadResumed`].
    ThreadResumeNow {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Schedules a durable timer to resume a Thread that is
    /// [`WaitingForReset`](crate::thread::ThreadState::WaitingForReset) at its recorded reset
    /// time. Refused with [`ErrorCode::NoResetTime`] when the Harness reported no reset time.
    /// Steady answers [`ResponseBody::ThreadResumeScheduled`].
    ThreadResumeAtReset {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Asks for every Thread. Steady answers [`ResponseBody::ThreadList`].
    ThreadList,
    /// Searches across every Thread log (active, archived, migrated, workflow, and Subagent
    /// content) using SQLite FTS5 trigram search, with a capped scan fallback for queries shorter
    /// than 3 characters. Steady answers [`ResponseBody::ThreadSearchResults`].
    ThreadSearch {
        /// Query text to search for (case- and diacritic-insensitive substring match).
        query: String,
        /// Restrict results to Threads belonging to this Project.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<ProjectId>,
        /// Restrict results to items recorded under this Harness id (such as `"claude"` or `"pi"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness: Option<String>,
        /// Restrict results to items of these searchable kinds. Empty includes every kind.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<SearchItemKind>>"))]
        kinds: Vec<SearchItemKind>,
        /// Restrict results to items with this origin.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<Origin>,
        /// Maximum number of hits to return. Defaults to [`DEFAULT_SEARCH_LIMIT`] and is capped
        /// at [`MAX_SEARCH_LIMIT`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// Fuzzy-matches file paths across a Project or Worktree while honouring `.gitignore`. Steady
    /// answers [`ResponseBody::FileSearchResults`].
    FileSearch {
        /// The Project to search. Either `project_id` or `cwd` must be given; when both are
        /// given, `cwd` selects the Worktree (or subdirectory) within that Project to search.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<ProjectId>,
        /// An absolute path to a Project checkout or Worktree directory to search.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        /// Fuzzy query to match against paths relative to the search root. An empty query returns
        /// paths in sorted order up to `limit`.
        query: String,
        /// Maximum number of matches to return. Defaults to [`DEFAULT_FILE_SEARCH_LIMIT`] and is
        /// capped at [`MAX_FILE_SEARCH_LIMIT`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// Suggests git repositories that zoxide knows on this Environment and that aren't Projects
    /// yet, checking each with the `.git`-directory rule of Project root discovery. Without a
    /// `zoxide` on Steady's PATH there are none. Steady answers
    /// [`ResponseBody::DirectorySuggestions`].
    DirectorySuggest {
        /// Matched against each repository's path, ignoring case. Without it, every repository
        /// matches.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query: Option<String>,
        /// Maximum number of directories to return. Defaults to
        /// [`DEFAULT_DIRECTORY_SUGGEST_LIMIT`] and is capped at [`MAX_DIRECTORY_SUGGEST_LIMIT`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    /// Sends a Thread's agent a message. Steady answers [`ResponseBody::ThreadSent`] once it has
    /// the message, which is before the Harness does.
    ///
    /// While the Thread works, the message is a follow-up: it steers the running Turn, or it joins
    /// the Thread's [queue](crate::thread::ThreadQueue), whose messages go out one by one as Turns
    /// end. It
    /// always queues where the running Harness can't be steered, or is about to be replaced because
    /// the Thread runs on something else now. A steer is refused with
    /// [`ErrorCode::QuestionPending`] while the agent waits for the answer to a question.
    ThreadSend {
        /// The Thread.
        thread_id: ThreadId,
        /// The message: not blank, and at most [`MAX_MESSAGE_LEN`] long.
        text: String,
        /// What becomes of it while the Thread works. Without this, `threads.follow_up` in
        /// Steady's settings says so.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        follow_up: Option<FollowUp>,
        /// The files sent with it, at most [`MAX_MESSAGE_ATTACHMENTS`], in the order that the text
        /// refers to them. Each was [uploaded](Self::AttachmentUpload) before. The agent gets the
        /// text as it is, and then the files in this order.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<ContentRef>>"))]
        attachments: Vec<ContentRef>,
    },
    /// Stores a file, for a message or a Draft to refer to. Steady answers
    /// [`ResponseBody::AttachmentUploaded`].
    ///
    /// Steady deletes the file a day after the last Thread, Draft or Pending message that uses it is
    /// gone, or a day after the upload when nothing ever did. A file that it has already isn't
    /// stored again.
    AttachmentUpload {
        /// The file's name: not blank, without a directory or control characters, and at most
        /// [`MAX_ATTACHMENT_NAME_LEN`] long.
        name: String,
        /// What is in the file, carried on the wire as canonical standard RFC 4648 base64 (with `=`
        /// padding). More than [`MAX_ATTACHMENT_LEN`] bytes are refused with
        /// [`ErrorCode::AttachmentTooLarge`]. The client library answers that itself for a file that
        /// fits in no frame.
        #[serde(with = "crate::base64_bytes")]
        #[cfg_attr(feature = "ts", ts(type = "string"))]
        bytes: Vec<u8>,
    },
    /// Asks where a stored file is on the Environment. Steady answers
    /// [`ResponseBody::AttachmentPath`].
    AttachmentPath {
        /// The file.
        content_ref: ContentRef,
    },
    /// Interrupts a Thread's Turn, whether it is running or about to. Steady answers
    /// [`ResponseBody::ThreadInterruptRequested`] once it has recorded the request; the
    /// Thread log says when the Turn has ended.
    ///
    /// It interrupts only the Turn. A steer that the agent hasn't read yet, and what is in the
    /// Thread's [queue](crate::thread::ThreadQueue), go out after it. [`ThreadStop`](Self::ThreadStop)
    /// stops more.
    ThreadInterrupt {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Interrupts a Thread's Turn, if there is one, and sends a message that starts the next.
    /// Steady answers [`ResponseBody::ThreadSent`].
    ///
    /// A steer that the agent hasn't read yet goes out again before the message, where the Harness
    /// can give it back, so that it doesn't stay in the session unanswered.
    ThreadInterruptAndSend {
        /// The Thread.
        thread_id: ThreadId,
        /// The message: not blank, and at most [`MAX_MESSAGE_LEN`] long.
        text: String,
        /// The files sent with it, as in a [`ThreadSend`](Self::ThreadSend).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<ContentRef>>"))]
        attachments: Vec<ContentRef>,
    },
    /// Stops a Thread, and every Delegated thread that it launched, at any depth. Steady answers
    /// [`ResponseBody::ThreadStopRequested`] once it has recorded the request, or refuses with
    /// [`ErrorCode::ThreadNotWorking`] when none of them does anything.
    ///
    /// - **The Thread itself:** while it works, only its Turn is interrupted, and its Background
    ///   work goes on, except where the Harness ends both. When it is idle, all of its Background
    ///   work is stopped, and the agent starts no Turn because of that.
    /// - **The Delegated threads:** both the Turn and the Background work of each end, and so do
    ///   the messages that its agent hasn't read.
    ///
    /// The queue of each Thread it stops is [held](crate::thread::ThreadQueue::held), so that no
    /// queued message sets the agent to work again. For the same reason, a message that the Thread's
    /// own agent hasn't read is withdrawn, where the Harness can give it back, and goes to the front
    /// of the queue under a new id.
    ThreadStop {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Takes back a message that was sent but that the agent hasn't read, to edit or cancel it.
    /// Steady answers [`ResponseBody::ThreadMessageWithdrawn`] once the Harness has said whether
    /// that was in time. The message then has its end in the Thread log: a
    /// [`Withdraw`](crate::thread_log::Patch::Withdraw) or the Turn that read it.
    ///
    /// It needs a Harness whose live capabilities include `withdraw_steer`, unless Steady hasn't
    /// given the Harness the message yet.
    ThreadMessageWithdraw {
        /// The Thread.
        thread_id: ThreadId,
        /// The message's `user_message` item.
        item_id: ItemId,
    },
    /// Changes a message in a Thread's [queue](crate::thread::ThreadQueue). Steady
    /// answers [`ResponseBody::ThreadQueueEdited`].
    ThreadQueueEdit {
        /// The Thread.
        thread_id: ThreadId,
        /// The queued message.
        item_id: ItemId,
        /// Its new text: not blank, and at most [`MAX_MESSAGE_LEN`] long.
        text: String,
        /// The files sent with it, as in a [`ThreadSend`](Self::ThreadSend). Without this, it keeps
        /// the ones it has.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachments: Option<Vec<ContentRef>>,
    },
    /// Takes a message out of a Thread's queue without sending it. Steady answers
    /// [`ResponseBody::ThreadQueueCancelled`].
    ThreadQueueCancel {
        /// The Thread.
        thread_id: ThreadId,
        /// The queued message.
        item_id: ItemId,
    },
    /// Moves a message to another place in a Thread's queue. Steady answers
    /// [`ResponseBody::ThreadQueueMoved`].
    ThreadQueueMove {
        /// The Thread.
        thread_id: ThreadId,
        /// The queued message.
        item_id: ItemId,
        /// The queued message that it comes right before, or `None` for the end of the queue.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<ItemId>,
    },
    /// Sends a queued message now, ahead of the others: it steers the running Turn where the
    /// Harness can do that, and otherwise interrupts the Turn first, as a
    /// [`ThreadInterruptAndSend`](Self::ThreadInterruptAndSend) does. Steady answers
    /// [`ResponseBody::ThreadSent`].
    ThreadQueueSendNow {
        /// The Thread.
        thread_id: ThreadId,
        /// The queued message.
        item_id: ItemId,
    },
    /// Changes what a Thread runs on. Steady answers [`ResponseBody::ThreadOptionsSet`].
    ///
    /// A change applies at once where the running Harness can make it, and otherwise from the
    /// next Turn on: Steady then replaces the Harness's process once the running Turn has ended.
    /// While a switch to another profile waits for the Turn to end, the running Turn gets only a
    /// narrower access level or plan mode, and the rest applies from the next process on.
    ///
    /// Another Harness profile always takes a new process, and the Thread log gets a
    /// [`ProfileChanged`](crate::thread_log::ItemKind::ProfileChanged) item at once. The Harness
    /// session goes on when both profiles have the same Continuation key, and otherwise a
    /// Handoff starts another. A profile of another Harness drops the model, the effort and
    /// the model options that the request doesn't name, because each Harness has its own. One that
    /// bills another account drops the options of the category `speed`, unless the request names
    /// one, and the Thread log says so.
    ThreadSetOptions {
        /// The Thread.
        thread_id: ThreadId,
        /// What to change.
        options: ThreadOptions,
        /// What to do when switching profile while Background work runs on the current process.
        /// Without this, Steady refuses with [`ErrorCode::BackgroundWorkRunning`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_background_work: Option<ProfileSwitchTiming>,
    },
    /// Applies pending Harness profile settings changes to a Thread's running process now,
    /// without waiting for its Background work to finish. Steady answers
    /// [`ResponseBody::ThreadProfileSettingsApplied`].
    ThreadApplyProfileSettings {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Cancels a profile switch that was waiting for a Thread's Background work to finish.
    /// Steady answers [`ResponseBody::ThreadProfileSwitchCancelled`].
    ThreadCancelProfileSwitch {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Starts a Fresh session: the Thread's next message goes to a new Harness session, which
    /// knows nothing of what came before. Steady answers
    /// [`ResponseBody::ThreadFreshSessionStarted`] once the
    /// [`FreshSession`](crate::thread_log::ItemKind::FreshSession) item is in the Thread log.
    ///
    /// A Thread that is working is refused, because its Turn belongs to the session before.
    ThreadFreshSession {
        /// The Thread.
        thread_id: ThreadId,
        /// What to do when Background work runs on the current process. Without this, Steady
        /// refuses with [`ErrorCode::BackgroundWorkRunning`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_background_work: Option<FreshSessionBackgroundWork>,
    },
    /// Forks a Thread at an item of its Thread log into a new Thread, starting with its parent's
    /// profile, model, effort, model options, access level and plan mode. Steady answers
    /// [`ResponseBody::ThreadForked`].
    ///
    /// The new Thread's log starts with [`ForkOrigin`](crate::thread_log::ItemKind::ForkOrigin),
    /// followed by copies of the parent's kept items up to and including `item_id`. Where the
    /// Harness can fork natively at that item's anchor, the new Thread starts with a native Fork
    /// of that Harness session; otherwise the copies keep no anchors and the new session starts
    /// with a Handoff.
    ThreadFork {
        /// The Thread to fork from.
        thread_id: ThreadId,
        /// The last item of the parent's Thread log that the Fork keeps.
        item_id: ItemId,
        /// The new Thread's title, if it gets one now: not blank, and at most [`MAX_TITLE_LEN`]
        /// long.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Rewinds a Thread's conversation back to `target_item_id` without deleting history. Steady
    /// writes a [`Rewind`](crate::thread_log::ItemKind::Rewind) marker and
    /// [`MarkRewound`](crate::thread_log::Patch::MarkRewound) patches for every kept item after
    /// `target_item_id`, rewinds the Harness natively where supported or starts a new session
    /// with a Handoff otherwise, and answers [`ResponseBody::ThreadRewound`].
    ///
    /// When `mode` is [`RewindMode::FilesToo`], Steady also restores the working tree from the
    /// target Turn's hidden git checkpoint (its `start` checkpoint for a Turn's user message, or
    /// its `end` checkpoint for any later item), refusing with [`ErrorCode::WorkspaceShared`] when
    /// another live Thread shares the workspace and restoring from a `pre-rewind` safety ref on
    /// any failure.
    ///
    /// A Thread that is working or has open requests is refused with [`ErrorCode::ThreadWorking`].
    ThreadRewind {
        /// The Thread to rewind.
        thread_id: ThreadId,
        /// The last item the Thread keeps.
        target_item_id: ItemId,
        /// What the Rewind takes back. Defaults to [`RewindMode::ConversationOnly`].
        #[serde(default)]
        mode: RewindMode,
    },
    /// Rewinds a Thread to before one of its messages, as a [`ThreadRewind`](Self::ThreadRewind)
    /// does to after an item: the message goes too, with all that followed from it. The rest of a
    /// Turn that ran already when the message was sent stays. Where none of the conversation is
    /// kept, the Thread's next message starts a new Harness session. Steady answers
    /// [`ResponseBody::ThreadRewound`].
    ///
    /// When `mode` is [`RewindMode::FilesToo`], the working tree is restored from the `start`
    /// checkpoint of the Turn that the message opened. There is none for a message that steered a
    /// Turn which had done some work, or that no Turn took, so those are refused with
    /// [`ErrorCode::CheckpointUnavailable`]. Other refusals are those of a
    /// [`ThreadRewind`](Self::ThreadRewind), and an item that is no message is refused with
    /// [`ErrorCode::InvalidItem`].
    ThreadRewindBefore {
        /// The Thread to rewind.
        thread_id: ThreadId,
        /// The message's `user_message` item.
        item_id: ItemId,
        /// What the Rewind takes back. Defaults to [`RewindMode::ConversationOnly`].
        #[serde(default)]
        mode: RewindMode,
    },
    /// Asks for a unified diff patch for one of a Thread's four diff ranges: a single Turn, the
    /// whole Thread, uncommitted workspace changes, or the branch against its base ref. Steady
    /// answers [`ResponseBody::ThreadDiff`], labelling any Turns in the range that pulled or
    /// merged external commits.
    ThreadDiff {
        /// The Thread.
        thread_id: ThreadId,
        /// Which diff range to compute.
        range: DiffRange,
        /// Ignore whitespace changes (`git diff -w`). Defaults to `false`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        ignore_whitespace: bool,
    },
    /// Says that the user has read a Thread's log as far as `seq`. Steady moves the Thread's
    /// read watermark, which every Device shares, up to it: never back, and never past the end
    /// of the log. It answers [`ResponseBody::ThreadMarkedRead`].
    ThreadMarkRead {
        /// The Thread.
        thread_id: ThreadId,
        /// The seq of the last entry that was read.
        seq: u64,
    },
    /// Pins a Thread to the top of its list. A pinned Thread is never archived automatically, and
    /// pinning an archived Thread makes it active again. Any pending pull-request-close or
    /// end-of-step auto-archive is cancelled. Steady answers [`ResponseBody::ThreadPinned`].
    ThreadPin {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Unpins a Thread. Steady answers [`ResponseBody::ThreadUnpinned`].
    ThreadUnpin {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Archives a Thread by hand: marks it archived, unpins it, ends all of its Terminals, stops
    /// its Background work and unfinished Delegated threads, and drops the messages from Stead
    /// that wait to start a Turn.
    /// Steady answers [`ResponseBody::ThreadArchived`].
    ThreadArchive {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Makes an archived Thread active again. Steady answers [`ResponseBody::ThreadUnarchived`].
    ThreadUnarchive {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Permanently deletes a Thread: removes its log and index records, stops unfinished
    /// Delegated threads, ends its Terminals, removes unreferenced checkpoint refs, and fires the
    /// deletion cleanup hook (for search rows and optional Worktree removal). Steady answers
    /// [`ResponseBody::ThreadDeleted`].
    ThreadDelete {
        /// The Thread.
        thread_id: ThreadId,
        /// Whether to request optional removal of the Thread's Worktree in the cleanup hook.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        remove_worktree: bool,
    },
    /// Stores or clears a Thread's unsent composer Draft, synced across Devices. An omitted or
    /// empty `text` clears the Draft, unless there are `attachments`. Steady answers
    /// [`ResponseBody::ThreadDraftSet`].
    ThreadSetDraft {
        /// The Thread.
        thread_id: ThreadId,
        /// The unsent composer text, at most [`MAX_MESSAGE_LEN`] bytes long, or `None` to clear.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// The Draft's Attachments, as in a [`ThreadSend`](Self::ThreadSend). They take the place of
        /// the ones it had. Without this, it keeps those, unless `text` is omitted or empty too.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachments: Option<Vec<ContentRef>>,
    },
    /// Sets or clears a Thread's title on behalf of the user, marking `title_user_set` so Harness
    /// and automatic title updates leave it alone, and pushes the new title to the Harness when
    /// supported. Steady answers [`ResponseBody::ThreadRenamed`].
    ThreadRename {
        /// The Thread.
        thread_id: ThreadId,
        /// Its new title: not blank and at most [`MAX_TITLE_LEN`] bytes long, or `None` to clear.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Asks Steady to regenerate a Thread's title from the user's messages, even when
    /// `titles.auto` is disabled, the title was previously set by the user, or the title was
    /// already refined. Refused with [`ErrorCode::NoMessages`] when the Thread has no eligible
    /// user messages. Steady answers [`ResponseBody::ThreadTitleRegenerateRequested`] once the
    /// job is queued; the Thread's Environment index record updates when the title is ready.
    ThreadRegenerateTitle {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// Runs Steady's Worktree cleanup sweep and hidden PR head ref pruning on demand. Steady
    /// answers [`ResponseBody::WorktreePruned`].
    ///
    /// When `dry_run` is `true`, nothing is deleted on disk or in git; the response lists what
    /// would be removed and every kept Worktree with the exact reason it was kept.
    WorktreePrune {
        /// Preview what would be removed and why each remaining Worktree is kept, without
        /// deleting anything.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        dry_run: bool,
    },
    /// Brings the Harness sessions on this machine that Steady doesn't know in as Threads, and adds
    /// what is new in the ones it brought in before, until Steady has run a Turn in their Thread.
    /// The sessions stay where they are. It can take minutes, and Steady answers
    /// [`ResponseBody::MigrationRan`] when it is done.
    MigrationRun {
        /// The ids of the Harnesses whose sessions to bring in: `claude`, `pi`, `agy`, `codex`,
        /// `gemini`, `opencode` or `copilot`. All of them without any. Another one is refused with
        /// [`ErrorCode::UnknownHarness`].
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<Vec<String>>"))]
        harnesses: Vec<String>,
        /// Whether what T3 Code on this machine knows about the sessions decides their Threads'
        /// titles, Projects and more.
        t3_overlay: bool,
        /// Whether to change nothing, and only report what a run would do.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        dry_run: bool,
    },
    /// Links a pull request or an issue to a Thread by hand. A pull request that is linked so is
    /// [owned](crate::forge::PullRequestCard::owned) by the Thread from then on, even if an agent
    /// or a workflow had linked it already. Steady answers [`ResponseBody::ThreadLinked`] before
    /// it has looked the link up on the forge: the Thread's
    /// [`thread_links`](crate::forge::THREAD_LINKS_RECORD_KIND) record says what it found.
    ThreadLink {
        /// The Thread.
        thread_id: ThreadId,
        /// The page of the pull request or issue, such as
        /// `https://github.com/owner/repo/pull/57`. Whatever follows the number is ignored.
        url: String,
    },
    /// Stops one of a Thread's running Subagents, where its Harness's live capabilities include
    /// that. Steady answers [`ResponseBody::SubagentStopRequested`]. One that doesn't carry
    /// these requests out yet answers [`ErrorCode::UnknownRequest`].
    SubagentStop {
        /// The Thread.
        thread_id: ThreadId,
        /// The Subagent.
        subagent_id: SubagentId,
    },
    /// Moves a running Subagent to the background, so that the Turn goes on without waiting
    /// for it, where the Harness's live capabilities include that. Steady answers
    /// [`ResponseBody::SubagentBackgroundRequested`].
    SubagentBackground {
        /// The Thread.
        thread_id: ThreadId,
        /// The Subagent.
        subagent_id: SubagentId,
    },
    /// Sends a running Subagent a message, where the Harness's live capabilities include that.
    /// Steady answers [`ResponseBody::SubagentSteerRequested`]. Without that capability, the
    /// client asks the parent Thread to pass the message on, with a
    /// [`ThreadSend`](Self::ThreadSend).
    SubagentSteer {
        /// The Thread.
        thread_id: ThreadId,
        /// The Subagent.
        subagent_id: SubagentId,
        /// The message: not blank, and at most [`MAX_MESSAGE_LEN`] long.
        text: String,
    },
    /// Answers an open approval request on a Thread. The first valid answer wins; a later one is
    /// refused with [`ErrorCode::AlreadyAnswered`]. Steady answers
    /// [`ResponseBody::ApprovalAnswered`].
    ApprovalAnswer {
        /// The Thread.
        thread_id: ThreadId,
        /// The Harness's id for the approval request.
        request_id: HarnessRequestId,
        /// The option chosen from the request's options.
        option_id: ApprovalOptionId,
        /// Optional message sent along with the answer, such as why it was denied.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    /// Answers an open question on a Thread. An answer that fails the question's checks is
    /// refused with [`ErrorCode::InvalidAnswer`] and leaves the question open. The first valid
    /// answer wins; a later one is refused with [`ErrorCode::AlreadyAnswered`]. Steady answers
    /// [`ResponseBody::QuestionAnswered`].
    QuestionAnswer {
        /// The Thread.
        thread_id: ThreadId,
        /// The Harness's id for the question.
        request_id: HarnessRequestId,
        /// One answer to each of the question's prompts.
        answers: Vec<PromptAnswer>,
    },
    /// Dismisses an open question on a Thread without answering it, to reply with a message instead.
    /// Steady answers [`ResponseBody::QuestionDismissed`].
    QuestionDismiss {
        /// The Thread.
        thread_id: ThreadId,
        /// The Harness's id for the question.
        request_id: HarnessRequestId,
    },
    /// Stops one entry of a Thread's Background work, where its Harness's live capabilities
    /// include `stop_background_work`. Steady answers
    /// [`ResponseBody::BackgroundWorkStopRequested`].
    BackgroundWorkStop {
        /// The Thread.
        thread_id: ThreadId,
        /// The entry's id, as reported in the Thread's Environment index record.
        work_id: BackgroundWorkId,
    },
    /// Asks for the JSON Schema of `steady.toml`, the file with Steady's settings. Steady answers
    /// [`ResponseBody::SettingsSchema`].
    SettingsSchema,
    /// Asks for the text of `steady.toml`, to show or [change](crate::settings#changing-them).
    /// Steady answers [`ResponseBody::SettingsText`].
    SettingsText,
    /// Changes single settings in `steady.toml`: all of the edits, in order, or none. Steady
    /// answers [`ResponseBody::SettingsWritten`].
    ///
    /// It refuses when the file is no longer at `base`, and when it would refuse the file with
    /// the edits made.
    SettingsEdit {
        /// The revision that the edits are for.
        base: SettingsRevision,
        /// The edits.
        edits: Vec<SettingsEdit>,
    },
    /// Replaces the text of `steady.toml`. Steady answers [`ResponseBody::SettingsWritten`], or
    /// refuses as for a [`SettingsEdit`](Self::SettingsEdit).
    SettingsReplace {
        /// The revision that the text is a new version of.
        base: SettingsRevision,
        /// The whole new text, at most
        /// [`MAX_SETTINGS_LEN`](crate::settings::MAX_SETTINGS_LEN) long.
        text: String,
    },
    /// Puts a secret in Steady's [secret store](crate::settings#secrets), in place of any with
    /// that name. Steady answers [`ResponseBody::SecretSet`].
    SecretSet {
        /// Its name: not blank, without control characters, at most
        /// [`MAX_SECRET_NAME_LEN`](crate::settings::MAX_SECRET_NAME_LEN) long, and not one of
        /// [Steady's own](crate::settings::RESERVED_SECRET_PREFIX).
        name: String,
        /// Its value: not empty, and at most
        /// [`MAX_SECRET_LEN`](crate::settings::MAX_SECRET_LEN) long.
        value: SecretText,
    },
    /// Asks for the names of the secrets in the store. Steady answers
    /// [`ResponseBody::SecretList`].
    SecretList,
    /// Removes a secret from the store. Settings that refer to it stay as they are. Steady
    /// answers [`ResponseBody::SecretRemoved`].
    SecretRemove {
        /// Its name.
        name: String,
    },
    /// Asks for every Harness that Steady knows, installed or not, with its profiles. Steady answers
    /// [`ResponseBody::HarnessList`].
    ///
    /// It can take some seconds, because Steady runs each binary it finds to ask for its version.
    HarnessList,
    /// Asks which models a Harness profile has, and which effort levels each takes. Steady answers
    /// [`ResponseBody::ModelList`].
    ///
    /// It can take some seconds when Steady reads the list from the Harness, so later requests can
    /// be answered first.
    ModelList {
        /// The Harness profile's slug.
        profile: String,
        /// Read the list from the Harness again, instead of returning the stored one.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        refresh: bool,
        /// A Thread whose current model should be included with unknown effort levels if the
        /// Harness doesn't list it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id: Option<ThreadId>,
    },
    /// Asks what is wrong with Steady, and what it runs on. Steady answers
    /// [`ResponseBody::Doctor`].
    ///
    /// It can take some seconds, because Steady runs each Harness to ask for its version.
    Doctor,
    /// Asks for every holder, orphans too. Steady answers [`ResponseBody::HoldersList`].
    HoldersList,
    /// Sends a signal to the process group of a holder's child. Steady answers
    /// [`ResponseBody::HolderKilled`], or refuses with [`ErrorCode::UnknownHolder`].
    ///
    /// An orphan holder also ends once its child has. One that Steady knows ends as it does when
    /// its child ends by itself.
    HolderKill {
        /// The holder, as a [`HolderInfo::id`] names it.
        holder_id: String,
        /// The signal to send.
        signal: HolderSignal,
    },
    /// Starts a sign-in Terminal: the TUI of a profile's Harness, with the profile's environment and
    /// home, where the user signs in. Steady answers [`ResponseBody::ProfileSignInStarted`], or
    /// refuses with [`ErrorCode::SignInUnsupported`] where the Harness has no TUI that Steady can
    /// start.
    ///
    /// The Terminal is ephemeral, and belongs to no Project and no Thread. It ends when the TUI
    /// exits, or after 10 minutes with no View attached. Then Steady asks the Harness for its
    /// version again.
    ProfileSignIn {
        /// The profile's slug.
        profile: String,
    },
    /// Asks for every Project. Steady answers [`ResponseBody::ProjectList`].
    ProjectList,
    /// Resolves a directory inside a repository or one of its git worktrees to its Project, via
    /// `git rev-parse --git-common-dir`. Steady answers [`ResponseBody::ProjectResolved`].
    ProjectResolve {
        /// An absolute path to a directory on the Environment.
        cwd: String,
    },
    /// Adds a git repository as a Project. A directory that isn't a git repository is refused
    /// with [`ErrorCode::NotAGitRepository`] and a hint to run `git init`. Steady answers
    /// [`ResponseBody::ProjectAdded`].
    ProjectAdd {
        /// An absolute path to a directory inside the git repository. Steady stores the
        /// repository's main working tree path.
        path: String,
        /// The Project's title, if it gets one now: not blank, and at most [`MAX_TITLE_LEN`]
        /// long.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Clones a git repository (by URL or `owner/repo`) into `destination`, or into
    /// `project.clone_dir` from `steady.toml`, and adds it as a Project. Steady answers
    /// [`ResponseBody::ProjectCloned`].
    ProjectClone {
        /// A git remote URL or GitHub `owner/repo` shorthand.
        source: String,
        /// The absolute path to clone into. Without this, Steady clones into
        /// `<project.clone_dir>/<repo>`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        destination: Option<String>,
        /// The Project's title, if it gets one now: not blank, and at most [`MAX_TITLE_LEN`]
        /// long.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Changes a Project's title, or clears it so clients show the directory's name again.
    /// Steady answers [`ResponseBody::ProjectRenamed`].
    ProjectRename {
        /// The Project.
        project_id: ProjectId,
        /// Its new title: not blank and at most [`MAX_TITLE_LEN`] long, or `None` to clear it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Updates a Project's repository path and rewrites `[projects."<path>"]` overrides in
    /// `steady.toml` via compare-and-swap. Steady answers [`ResponseBody::ProjectMoved`].
    ProjectMove {
        /// The Project.
        project_id: ProjectId,
        /// The repository's new absolute path on the Environment.
        path: String,
    },
    /// Removes a Project from Steady without touching its repository on disk, and closes its
    /// Terminals. Refused with
    /// [`ErrorCode::ProjectHasThreads`] while Threads belong to it unless `force` is set.
    /// Steady answers [`ResponseBody::ProjectRemoved`].
    ProjectRemove {
        /// The Project.
        project_id: ProjectId,
        /// Remove even while Threads belong to the Project, leaving those Threads unlinked.
        #[serde(default)]
        force: bool,
    },
    /// Removes a Project, closes its Terminals and permanently deletes all of its Threads, without
    /// touching the repository on disk. Refused with [`ErrorCode::ConfirmationRequired`] unless `confirm`
    /// is `true`. Steady answers [`ResponseBody::ProjectDeleted`].
    ProjectDelete {
        /// The Project.
        project_id: ProjectId,
        /// Explicit confirmation that the Project's Threads should be permanently deleted.
        confirm: bool,
    },
    /// Asks for a Project's pi project-trust decision (both Stead's stored answer and any saved
    /// decision in pi's `trust.json` covering the Project root). Steady answers
    /// [`ResponseBody::ProjectTrust`].
    ProjectTrust {
        /// The Project.
        project_id: ProjectId,
    },
    /// Sets or clears Stead's stored pi project-trust decision for a Project. Passing `None`
    /// clears Stead's override so any saved decision in pi's `trust.json` applies again. A change
    /// applies from the next pi launch, and a decision settles any open project-trust question on
    /// the Project. Steady answers [`ResponseBody::ProjectTrustSet`].
    ProjectSetTrust {
        /// The Project.
        project_id: ProjectId,
        /// The new decision to store in Stead, or `None` to clear Stead's stored answer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decision: Option<ProjectTrustDecision>,
    },
    /// Tells Steady what a View of the client shows, and when the user last did something. Steady
    /// answers [`ResponseBody::ViewActivityNoted`].
    ///
    /// It holds for this connection only. The client sends it anew on the next one, so it doesn't
    /// count as mutating.
    ViewActivity {
        /// What the View shows.
        object: ViewedObject,
        /// Whether the View has the focus, in a terminal that has it.
        focused: bool,
        /// When the user last pressed a key or used the mouse in the client.
        last_input: Timestamp,
    },
    /// Tells Steady that a View of `object` on this connection has closed. Steady answers
    /// [`ResponseBody::ViewClosed`].
    ///
    /// It holds for this connection only, so it doesn't count as mutating.
    ViewClose {
        /// What the closed View showed.
        object: ViewedObject,
    },
    /// Aggregates per-Turn token and cost usage on this Environment over a time window,
    /// bucketed in an IANA time zone. Steady answers [`ResponseBody::UsageReport`].
    /// Boxed because [`UsageReportRequest`] is larger than other request variants.
    UsageReport(Box<UsageReportRequest>),
    /// Replaces the running Steady with the `steady` at a path, in place: Steady keeps its
    /// process, its socket and every running Harness, and only the connections drop.
    ///
    /// When the restart works, Steady answers [`ResponseBody::SteadyRestarted`] on the
    /// client's next connection, where the client sends the request again. When it doesn't,
    /// the old Steady keeps running, and answers with [`ErrorCode::RestartFailed`].
    SteadyRestart {
        /// The `steady` to run: an absolute path on the Environment.
        path: String,
    },
    /// Asks Steady to exit cleanly, closing all client connections with
    /// [`CloseReason::StoppedOnRequest`](crate::CloseReason::StoppedOnRequest). Steady answers
    /// [`ResponseBody::SteadyStopping`] before closing connections and exiting.
    ///
    /// When `all` is `false`, every running holder (Harnesses and Terminals) stays running. When
    /// `all` is `true`, Steady stops every holder (`SIGHUP -> SIGTERM -> SIGKILL`) and marks
    /// owned objects ended: stopped by user before exiting.
    SteadyStop {
        /// Whether to stop every running holder too. Defaults to `false`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        all: bool,
    },
    /// Mints a one-time [pairing code](crate::pairing), which lets one new Device pair. Steady
    /// answers [`ResponseBody::PairMinted`].
    ///
    /// Only a client that Steady trusts can ask: a local one, one over SSH, or a paired Device.
    PairMint,
    /// Asks for the paired Devices and the outstanding pairing codes. Steady answers
    /// [`ResponseBody::DevicesList`].
    DevicesList,
    /// Revokes a Device, for good. Steady closes its connections at once with
    /// [`CloseReason::DeviceRevoked`](crate::CloseReason::DeviceRevoked), and revokes the
    /// outstanding pairing codes that it minted, so that it can't pair again with one of them.
    /// Steady answers [`ResponseBody::DeviceRevoked`], also to the Device itself. Revoking it again
    /// changes nothing.
    DeviceRevoke {
        /// The Device.
        device_id: Ulid,
    },
    /// Revokes an outstanding pairing code. Steady answers [`ResponseBody::PairCodeRevoked`].
    PairCodeRevoke {
        /// Which code.
        pairing_code: PairingCodeRef,
    },
    /// A request that adds one to a counter, answered with
    /// [`ResponseBody::TestIncremented`]. It exists only with the `test-support` feature,
    /// so that the conformance fixtures can show dedupe apart from any feature.
    #[cfg(feature = "test-support")]
    TestIncrement,
    /// A request of a kind this build doesn't know. It still decodes, so the server can
    /// answer it with [`ErrorCode::UnknownRequest`] instead of closing the connection.
    #[serde(other)]
    Unsupported,
}

impl RequestBody {
    /// A [`RequestBody::ThreadSend`] with every optional field at its serde default.
    pub fn thread_send(thread_id: ThreadId, text: impl Into<String>) -> Self {
        Self::thread_send_with_follow_up(thread_id, text, None)
    }

    /// A [`RequestBody::ThreadSend`] setting `follow_up` and leaving every other optional field
    /// at its serde default.
    pub fn thread_send_with_follow_up(
        thread_id: ThreadId,
        text: impl Into<String>,
        follow_up: Option<FollowUp>,
    ) -> Self {
        Self::ThreadSend {
            thread_id,
            text: text.into(),
            follow_up,
            attachments: Vec::new(),
        }
    }

    /// A [`RequestBody::ThreadInterruptAndSend`] with every optional field at its serde default.
    pub fn thread_interrupt_and_send(thread_id: ThreadId, text: impl Into<String>) -> Self {
        Self::ThreadInterruptAndSend {
            thread_id,
            text: text.into(),
            attachments: Vec::new(),
        }
    }

    /// A [`RequestBody::ThreadSetDraft`] with every optional field other than `text` at its serde
    /// default.
    pub fn thread_set_draft(thread_id: ThreadId, text: Option<String>) -> Self {
        Self::ThreadSetDraft {
            thread_id,
            text,
            attachments: None,
        }
    }

    /// Whether this request changes anything that outlives the connection's own subscriptions,
    /// and so must carry a `client_request_id`.
    pub fn mutates(&self) -> bool {
        match self {
            Self::Ping
            | Self::Subscribe { .. }
            | Self::Unsubscribe { .. }
            | Self::ThreadLogPage { .. }
            | Self::TerminalResize { .. }
            | Self::TerminalPalette { .. }
            | Self::ThreadList
            | Self::ThreadSearch { .. }
            | Self::FileSearch { .. }
            | Self::DirectorySuggest { .. }
            | Self::ThreadDiff { .. }
            | Self::SettingsSchema
            | Self::SettingsText
            | Self::SecretList
            | Self::HarnessList
            | Self::ModelList { .. }
            | Self::Doctor
            | Self::HoldersList
            | Self::DevicesList
            | Self::ProjectList
            | Self::ProjectResolve { .. }
            | Self::ProjectTrust { .. }
            | Self::ViewActivity { .. }
            | Self::ViewClose { .. }
            | Self::UsageReport(_)
            | Self::AttachmentPath { .. }
            | Self::Unsupported => false,
            Self::ThreadCreate { .. }
            | Self::ThreadSend { .. }
            | Self::AttachmentUpload { .. }
            | Self::ThreadInterrupt { .. }
            | Self::ThreadInterruptAndSend { .. }
            | Self::ThreadStop { .. }
            | Self::ThreadMessageWithdraw { .. }
            | Self::ThreadQueueEdit { .. }
            | Self::ThreadQueueCancel { .. }
            | Self::ThreadQueueMove { .. }
            | Self::ThreadQueueSendNow { .. }
            | Self::ThreadSetOptions { .. }
            | Self::ThreadApplyProfileSettings { .. }
            | Self::ThreadCancelProfileSwitch { .. }
            | Self::ThreadFreshSession { .. }
            | Self::ThreadFork { .. }
            | Self::ThreadRewind { .. }
            | Self::ThreadRewindBefore { .. }
            | Self::ThreadSetupRetry { .. }
            | Self::ThreadSetupContinue { .. }
            | Self::ThreadResumeNow { .. }
            | Self::ThreadResumeAtReset { .. }
            | Self::ThreadMarkRead { .. }
            | Self::ThreadPin { .. }
            | Self::ThreadUnpin { .. }
            | Self::ThreadArchive { .. }
            | Self::ThreadUnarchive { .. }
            | Self::ThreadDelete { .. }
            | Self::ThreadSetDraft { .. }
            | Self::ThreadRename { .. }
            | Self::ThreadRegenerateTitle { .. }
            | Self::ThreadLink { .. }
            | Self::WorktreePrune { .. }
            | Self::MigrationRun { .. }
            | Self::SubagentStop { .. }
            | Self::SubagentBackground { .. }
            | Self::SubagentSteer { .. }
            | Self::ApprovalAnswer { .. }
            | Self::QuestionAnswer { .. }
            | Self::QuestionDismiss { .. }
            | Self::BackgroundWorkStop { .. }
            | Self::SettingsEdit { .. }
            | Self::SettingsReplace { .. }
            | Self::SecretSet { .. }
            | Self::SecretRemove { .. }
            | Self::HolderKill { .. }
            | Self::ProfileSignIn { .. }
            | Self::ProjectAdd { .. }
            | Self::ProjectClone { .. }
            | Self::ProjectRename { .. }
            | Self::ProjectMove { .. }
            | Self::ProjectRemove { .. }
            | Self::ProjectDelete { .. }
            | Self::ProjectSetTrust { .. }
            | Self::TerminalOpen(_)
            | Self::TerminalClose { .. }
            | Self::TerminalRestart { .. }
            | Self::OpenItemsLayoutEdit { .. }
            | Self::PairMint
            | Self::DeviceRevoke { .. }
            | Self::PairCodeRevoke { .. }
            | Self::SteadyRestart { .. }
            | Self::SteadyStop { .. } => true,
            #[cfg(feature = "test-support")]
            Self::TestIncrement => true,
        }
    }
}

/// Which searchable item kind a [`RequestBody::ThreadSearch`] filters by or returns in a hit.
///
/// Later work may add kinds, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SearchItemKind {
    /// A [`UserMessage`](crate::thread_log::ItemKind::UserMessage).
    UserMessage,
    /// An [`AssistantMessage`](crate::thread_log::ItemKind::AssistantMessage), including Subagent
    /// messages and results.
    AssistantMessage,
    /// A [`Plan`](crate::thread_log::ItemKind::Plan).
    Plan,
    /// A [`SubagentStarted`](crate::thread_log::ItemKind::SubagentStarted) description and prompt.
    SubagentPrompt,
    /// A [`ToolCall`](crate::thread_log::ItemKind::ToolCall) input (never its output).
    ToolCall,
}

/// One match returned by [`RequestBody::ThreadSearch`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ThreadSearchHit {
    /// The Thread containing the matching item.
    pub thread_id: ThreadId,
    /// The Thread's title, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_title: Option<String>,
    /// The Project the Thread belongs to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    /// Whether the Thread is currently archived.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
    pub archived: bool,
    /// The matching item's id.
    pub item_id: ItemId,
    /// The Subagent scope containing the item, if it belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SubagentId>,
    /// Which searchable kind the item has.
    pub kind: SearchItemKind,
    /// How the item entered the Thread log.
    pub origin: Origin,
    /// The Harness id that produced the item, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// A short excerpt around the match, drawn from the Thread log (never stored in FTS5).
    pub snippet: String,
}

/// One fuzzy file-path match returned by [`RequestBody::FileSearch`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct FileSearchMatch {
    /// Path relative to the searched Project or Worktree root, using `/` separators.
    pub path: String,
    /// Fuzzy match score (higher is better). `0` for an empty query.
    pub score: i32,
}

/// When a profile switch takes effect while Background work runs on the Thread's process.
///
/// Later work may add variants, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProfileSwitchTiming {
    /// Replace the process once the running Turn ends (or now if idle), stopping any Background
    /// work.
    Now,
    /// Wait until no Background work is left, then apply the switch.
    WhenFinished,
}

/// What a [`RequestBody::ThreadFreshSession`] does with Background work running on the Thread's
/// process.
///
/// Later work may add variants, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FreshSessionBackgroundWork {
    /// Replace the process, stopping its Background work. A client offers this first.
    Stop,
    /// Keep the running process and its Background work, clearing only the conversation with the
    /// Harness's native Fresh session command. Commands are known to go on. Whether Claude's
    /// Subagents do hasn't been tested.
    Keep,
}

/// What a [`RequestBody::ThreadRewind`] or [`RequestBody::ThreadRewindBefore`] takes back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RewindMode {
    /// Only the conversation: the working tree is left alone.
    #[default]
    ConversationOnly,
    /// Both the conversation and the working tree files, restored from the target Turn's hidden
    /// git checkpoint.
    FilesToo,
}

/// Which range a [`RequestBody::ThreadDiff`] asks for.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DiffRange {
    /// What one Turn changed between its `start` and `end` checkpoints.
    Turn {
        /// The Turn to diff.
        turn_id: TurnId,
    },
    /// What the whole Thread changed, from its first kept Turn's `start` checkpoint to its last
    /// kept Turn's `end` checkpoint.
    Thread,
    /// Uncommitted changes currently in the Thread's working tree (tracked and untracked
    /// non-ignored files compared against `HEAD`, without touching the user's index).
    Uncommitted,
    /// The Thread's current branch (including uncommitted workspace changes) compared against its
    /// base ref from their merge-base.
    Branch {
        /// Override the base ref (such as `"origin/main"` or `"main"`). Without this, Steady
        /// detects the branch's base automatically.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
}

/// A Turn within a diff range that pulled or merged external commits into the working tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct DiffTurnLabel {
    /// The Turn that pulled or merged.
    pub turn_id: TurnId,
    /// What git operation brought external commits into the working tree during this Turn.
    pub kind: DiffTurnLabelKind,
}

/// Why a Turn is labelled in [`ResponseBody::ThreadDiff`]: it pulled or merged external commits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum DiffTurnLabelKind {
    /// The Turn ran `git pull` without creating a merge commit (fast-forward or rebase).
    Pulled,
    /// The Turn ran `git merge` or created a merge commit.
    Merged,
    /// The Turn both pulled and merged (for example a merge `git pull`, or both operations).
    PulledAndMerged,
}

/// What becomes of a message that is sent while a Thread works.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum FollowUp {
    /// The agent gets it in the running Turn, where its Harness can do that. Otherwise it queues.
    Steer,
    /// It waits in the Thread's queue until the Turn ends.
    Queue,
}

/// Whether a message was taken back in time, in a [`ResponseBody::ThreadMessageWithdrawn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum WithdrawalOutcome {
    /// The agent never read it, and never will.
    Withdrawn,
    /// The agent had read it already.
    AlreadyRead,
}

/// A Steady-created Worktree removed (or eligible for removal in a dry run) by
/// [`RequestBody::WorktreePrune`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct PrunedWorktree {
    /// The repository's main working tree path.
    pub repo: String,
    /// The Worktree's directory path.
    pub path: String,
    /// The branch the Worktree was on, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Whether its local branch was (or would be) deleted because it is merged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
    pub branch_deleted: bool,
}

/// A Steady-created Worktree kept by [`RequestBody::WorktreePrune`], with the exact reason it was
/// kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct KeptWorktree {
    /// The repository's main working tree path.
    pub repo: String,
    /// The Worktree's directory path.
    pub path: String,
    /// The branch the Worktree is on, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Machine-readable reason the Worktree was kept.
    pub reason: WorktreeKeepReason,
    /// Human-readable explanation of why the Worktree was kept.
    pub detail: String,
}

/// Why a Steady-created Worktree was kept during cleanup.
///
/// Later work may add reasons, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorktreeKeepReason {
    /// The Worktree is being created, recreated, or running its setup command.
    SetupInProgress,
    /// At least one Thread using the Worktree has Background work running.
    BackgroundWork,
    /// At least one Thread using the Worktree is working, waiting on the user, or has a Terminal
    /// running a foreground program.
    ThreadBusy,
    /// The Worktree has uncommitted changes (staged, unstaged, or untracked non-ignored files).
    UncommittedChanges,
    /// The Worktree has commits present on neither its upstream nor its pull request.
    UnpushedCommits,
    /// At least one Thread using the Worktree owns a pull request that is still open or whose
    /// state is not yet known.
    OpenPullRequest,
    /// At least one Thread using the Worktree is still active (not archived).
    ActiveThreads,
    /// All Threads using the Worktree are archived, but for fewer than
    /// `worktree.cleanup_after_days`.
    ArchivedRecently,
    /// No Thread belongs to the Worktree (for example, a Worktree made for a workflow or kept
    /// after Thread deletion).
    NoThreads,
    /// Steady could not verify the Worktree's git state (for example, the repository is missing
    /// or git failed), so it kept the Worktree safely.
    InspectionFailed,
    /// Removing the Worktree on disk failed, so it remains on disk.
    RemovalFailed,
}

/// A hidden `refs/stead/pulls/<n>` ref deleted (or eligible for deletion in a dry run) by
/// [`RequestBody::WorktreePrune`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct PrunedPullRef {
    /// The repository's main working tree path.
    pub repo: String,
    /// Full git ref name, such as `refs/stead/pulls/42`.
    pub ref_name: String,
    /// Pull request number.
    pub number: u64,
}

/// What a View shows, in a [`RequestBody::ViewActivity`] or [`RequestBody::ViewClose`].
///
/// Later work may add more, so matches outside this crate need a wildcard arm.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ViewedObject {
    /// One of Stead's pages.
    Page {
        /// The page.
        page: Page,
    },
    /// A Thread's View.
    Thread {
        /// The Thread.
        thread_id: ThreadId,
    },
    /// A Project's View.
    Project {
        /// The Project.
        project_id: ProjectId,
    },
    /// A Subagent's View within a Thread.
    Subagent {
        /// The parent Thread.
        thread_id: ThreadId,
        /// The Subagent.
        subagent_id: SubagentId,
    },
    /// A Terminal's View.
    Terminal {
        /// The Terminal.
        terminal_id: TerminalId,
    },
    /// The Needs you View.
    NeedsYou,
    /// The Settings View.
    Settings,
    /// An object of a kind, or a page, that this build doesn't know. It still decodes, so that
    /// the request doesn't close the connection.
    Unsupported,
}

// Not derived: `other` would only catch the kinds, not the pages.
impl<'de> Deserialize<'de> for ViewedObject {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum Wire {
            Page {
                page: Value,
            },
            Thread {
                thread_id: ThreadId,
            },
            Project {
                project_id: ProjectId,
            },
            Subagent {
                thread_id: ThreadId,
                subagent_id: SubagentId,
            },
            Terminal {
                terminal_id: TerminalId,
            },
            NeedsYou,
            Settings,
            #[serde(other)]
            Unsupported,
        }

        Ok(match Wire::deserialize(deserializer)? {
            Wire::Page { page } => {
                Page::deserialize(page).map_or(Self::Unsupported, |page| Self::Page { page })
            }
            Wire::Thread { thread_id } => Self::Thread { thread_id },
            Wire::Project { project_id } => Self::Project { project_id },
            Wire::Subagent {
                thread_id,
                subagent_id,
            } => Self::Subagent {
                thread_id,
                subagent_id,
            },
            Wire::Terminal { terminal_id } => Self::Terminal { terminal_id },
            Wire::NeedsYou => Self::NeedsYou,
            Wire::Settings => Self::Settings,
            Wire::Unsupported => Self::Unsupported,
        })
    }
}

/// One of Stead's pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Page {
    /// Workflows: Runs, Workflows, Pools and the Store.
    Workflows,
    /// Pull requests.
    PullRequests,
    /// Issues.
    Issues,
    /// Usage: quota, and cost and tokens.
    Usage,
}

impl Page {
    /// Every page, in the order that Stead lists them.
    pub const ALL: [Self; 4] = [
        Self::Workflows,
        Self::PullRequests,
        Self::Issues,
        Self::Usage,
    ];
}

/// The server's answer to a [`Request`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Response {
    /// The [`Request::id`] this answers.
    pub id: u64,
    /// The result, or why there is none. On the wire it is a `result` or an `error` field.
    #[serde(flatten)]
    pub outcome: Outcome,
}

/// How a request turned out: a result or a typed error.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The request succeeded.
    Result(ResponseBody),
    /// The request failed.
    Error(RequestError),
}

/// The result of a request that succeeded.
///
/// Each feature spec adds its own variants, so matches outside this crate need a wildcard
/// arm.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ResponseBody {
    /// The answer to [`RequestBody::Ping`].
    Pong,
    /// The answer to [`RequestBody::Subscribe`]. The stream's frames follow.
    Subscribed,
    /// The answer to a [`RequestBody::Subscribe`] to a Terminal. The snapshot's bytes follow
    /// in binary frames, then live output.
    TerminalAttached {
        /// The Terminal's size, which the snapshot was taken at. It isn't always the size the
        /// View asked for.
        size: TerminalSize,
        /// How many bytes of snapshot follow.
        snapshot_len: u64,
    },
    /// The answer to [`RequestBody::Unsubscribe`].
    Unsubscribed,
    /// The answer to [`RequestBody::ThreadLogPage`].
    ThreadLogPage {
        /// The items just before the one asked about, in order. There may be fewer than the
        /// limit even when there are older ones, so that the page fits in one frame, but there
        /// is always at least one if there is any, unless the limit is 0.
        items: Vec<Item>,
        /// Whether the log has items before these.
        has_older: bool,
    },
    /// The answer to [`RequestBody::TerminalResize`].
    TerminalResized,
    /// The answer to [`RequestBody::TerminalPalette`].
    TerminalPaletteSet,
    /// The answer to [`RequestBody::TerminalOpen`].
    TerminalOpened {
        /// The newly opened Terminal's id.
        terminal_id: TerminalId,
    },
    /// The answer to [`RequestBody::TerminalClose`].
    TerminalClosed,
    /// The answer to [`RequestBody::TerminalRestart`].
    TerminalRestarted,
    /// The answer to [`RequestBody::OpenItemsLayoutEdit`] when the edit was applied.
    OpenItemsLayoutEdited {
        /// The Thread's new layout revision after the edit.
        revision: u64,
    },
    /// The answer to [`RequestBody::OpenItemsLayoutEdit`] when the Thread's stored layout had
    /// moved past `base_revision`. The client re-applies its operation to `latest` and retries.
    OpenItemsLayoutConflict {
        /// The latest stored layout document.
        latest: Box<ThreadLayout>,
    },
    /// The answer to [`RequestBody::ThreadCreate`].
    ThreadCreated {
        /// The new Thread.
        // Boxed, so that not every response is as large as a Thread.
        thread: Box<Thread>,
    },
    /// The answer to [`RequestBody::ThreadList`].
    ThreadList {
        /// Every Thread, in the order they were created in.
        threads: Vec<Thread>,
    },
    /// The answer to [`RequestBody::ThreadSearch`].
    ThreadSearchResults {
        /// Matching items, ranked by relevance (FTS5 BM25) or newest-first for the short-query
        /// fallback scan.
        hits: Vec<ThreadSearchHit>,
        /// Whether the search hit the scan or result cap and more matches may exist.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        truncated: bool,
    },
    /// The answer to [`RequestBody::FileSearch`].
    FileSearchResults {
        /// Matching file paths ordered by descending score, then lexicographically by path.
        matches: Vec<FileSearchMatch>,
        /// Whether more matching files exist past the requested limit or scan cap.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        truncated: bool,
    },
    /// The answer to [`RequestBody::DirectorySuggest`].
    DirectorySuggestions {
        /// Canonical paths of the repositories, best match first and otherwise in zoxide's order.
        directories: Vec<String>,
    },
    /// The answer to [`RequestBody::ThreadSend`], [`RequestBody::ThreadInterruptAndSend`] and
    /// [`RequestBody::ThreadQueueSendNow`].
    ThreadSent {
        /// The message's `user_message` item. One that is `queued` is in the Thread's
        /// [queue](crate::thread::ThreadQueue) under this id, and gets the item once it is sent.
        item_id: ItemId,
        /// Whether Steady holds the message in the Thread's queue.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        queued: bool,
    },
    /// The answer to [`RequestBody::AttachmentUpload`].
    AttachmentUploaded {
        /// The file. Its [`content_ref`](StoredAttachment::content_ref) is what a request refers to
        /// it by.
        attachment: StoredAttachment,
    },
    /// The answer to [`RequestBody::AttachmentPath`].
    AttachmentPath {
        /// The file's absolute path on the Environment. Its name isn't the Attachment's. Nothing may
        /// write to it, since other messages can use the same file.
        path: String,
    },
    /// The answer to [`RequestBody::ThreadInterrupt`].
    ThreadInterruptRequested,
    /// The answer to [`RequestBody::ThreadStop`].
    ThreadStopRequested,
    /// The answer to [`RequestBody::ThreadMessageWithdraw`].
    ThreadMessageWithdrawn {
        /// Whether that was in time.
        outcome: WithdrawalOutcome,
    },
    /// The answer to [`RequestBody::ThreadQueueEdit`].
    ThreadQueueEdited,
    /// The answer to [`RequestBody::ThreadQueueCancel`].
    ThreadQueueCancelled,
    /// The answer to [`RequestBody::ThreadQueueMove`].
    ThreadQueueMoved,
    /// The answer to [`RequestBody::ThreadSetOptions`].
    ThreadOptionsSet {
        /// The Thread as it is now.
        // Boxed, so that not every response is as large as a Thread.
        thread: Box<Thread>,
    },
    /// The answer to [`RequestBody::ThreadApplyProfileSettings`].
    ThreadProfileSettingsApplied,
    /// The answer to [`RequestBody::ThreadCancelProfileSwitch`].
    ThreadProfileSwitchCancelled,
    /// The answer to [`RequestBody::ThreadFreshSession`].
    ThreadFreshSessionStarted,
    /// The answer to [`RequestBody::ThreadFork`].
    ThreadForked {
        /// The new forked Thread.
        // Boxed, so that not every response is as large as a Thread.
        thread: Box<Thread>,
    },
    /// The answer to [`RequestBody::ThreadRewind`] and [`RequestBody::ThreadRewindBefore`].
    ThreadRewound {
        /// The id of the Rewind marker written to the Thread log.
        rewind_id: RewindId,
    },
    /// The answer to [`RequestBody::ThreadDiff`].
    ThreadDiff {
        /// The unified diff patch (`git diff` format). Empty when there are no changes.
        patch: String,
        /// Whether `patch` was truncated to fit within Steady's frame limit.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        truncated: bool,
        /// The base ref compared against, for [`DiffRange::Branch`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_ref: Option<String>,
        /// Turns in the diff range that pulled or merged external commits into the working tree.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(
            feature = "ts",
            ts(optional = nullable, as = "Option<Vec<DiffTurnLabel>>")
        )]
        labeled_turns: Vec<DiffTurnLabel>,
    },
    /// The answer to [`RequestBody::ThreadSetupRetry`].
    ThreadSetupRetried,
    /// The answer to [`RequestBody::ThreadSetupContinue`].
    ThreadSetupContinued,
    /// The answer to [`RequestBody::ThreadResumeNow`].
    ThreadResumed,
    /// The answer to [`RequestBody::ThreadResumeAtReset`].
    ThreadResumeScheduled {
        /// When Steady will try to resume the Thread.
        resume_at: Timestamp,
    },
    /// The answer to [`RequestBody::ThreadMarkRead`].
    ThreadMarkedRead,
    /// The answer to [`RequestBody::ThreadPin`].
    ThreadPinned,
    /// The answer to [`RequestBody::ThreadUnpin`].
    ThreadUnpinned,
    /// The answer to [`RequestBody::ThreadArchive`].
    ThreadArchived,
    /// The answer to [`RequestBody::ThreadUnarchive`].
    ThreadUnarchived,
    /// The answer to [`RequestBody::ThreadDelete`].
    ThreadDeleted,
    /// The answer to [`RequestBody::ThreadSetDraft`].
    ThreadDraftSet,
    /// The answer to [`RequestBody::ThreadRename`].
    ThreadRenamed,
    /// The answer to [`RequestBody::ThreadRegenerateTitle`].
    ThreadTitleRegenerateRequested,
    /// The answer to [`RequestBody::ThreadLink`].
    ThreadLinked,
    /// The answer to [`RequestBody::WorktreePrune`].
    WorktreePruned {
        /// Whether this was a dry run (nothing was deleted).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        dry_run: bool,
        /// Steady-created Worktrees removed by this sweep (or that would be removed in a dry run).
        removed: Vec<PrunedWorktree>,
        /// Steady-created Worktrees kept by this sweep, with the exact reason each was kept.
        kept: Vec<KeptWorktree>,
        /// Hidden `refs/stead/pulls/<n>` refs deleted by this sweep (or that would be deleted in
        /// a dry run).
        pruned_pull_refs: Vec<PrunedPullRef>,
    },
    /// The answer to [`RequestBody::MigrationRun`].
    MigrationRan {
        /// Whether this was a dry run, which changed nothing.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        #[cfg_attr(feature = "ts", ts(optional = nullable, as = "Option<bool>"))]
        dry_run: bool,
        /// What it found and did.
        report: MigrationReport,
    },
    /// The answer to [`RequestBody::SubagentStop`].
    SubagentStopRequested,
    /// The answer to [`RequestBody::SubagentBackground`].
    SubagentBackgroundRequested,
    /// The answer to [`RequestBody::SubagentSteer`].
    SubagentSteerRequested,
    /// The answer to [`RequestBody::ApprovalAnswer`].
    ApprovalAnswered,
    /// The answer to [`RequestBody::QuestionAnswer`].
    QuestionAnswered,
    /// The answer to [`RequestBody::QuestionDismiss`].
    QuestionDismissed,
    /// The answer to [`RequestBody::BackgroundWorkStop`].
    BackgroundWorkStopRequested,
    /// The answer to [`RequestBody::SettingsSchema`].
    SettingsSchema {
        /// The JSON Schema. Besides the standard keywords, a setting's own schema can have:
        ///
        /// - `x-project`: `"overridable"` when a Project can override the setting, and `"only"`
        ///   when only a Project has it. Without this, only the Environment has it. The settings
        ///   that a Project can have are in the schema of `projects`, under
        ///   `additionalProperties`;
        /// - `x-sensitive`: `true` when its value, or each value in its table, is a secret, to
        ///   mask.
        schema: Value,
    },
    /// The answer to [`RequestBody::SettingsText`].
    SettingsText {
        /// The revision of the text.
        revision: SettingsRevision,
        /// The text, which is empty when there is no file.
        text: String,
    },
    /// The answer to [`RequestBody::SettingsEdit`] and [`RequestBody::SettingsReplace`].
    SettingsWritten {
        /// The revision that the file is at now.
        revision: SettingsRevision,
    },
    /// The answer to [`RequestBody::SecretSet`].
    SecretSet,
    /// The answer to [`RequestBody::SecretList`].
    SecretList {
        /// The secrets' names, in order.
        names: Vec<String>,
    },
    /// The answer to [`RequestBody::SecretRemove`].
    SecretRemoved,
    /// The answer to [`RequestBody::HarnessList`].
    HarnessList {
        /// Every Harness: the ones with an adapter of their own first, then the others that speak
        /// ACP, and last the plain `acp` one.
        harnesses: Vec<HarnessInfo>,
    },
    /// The answer to [`RequestBody::ModelList`].
    ModelList {
        /// The Harness profile's slug.
        profile: String,
        /// The models: `model_order` first, then the Harness's own order, plus `custom_models` and
        /// any Thread's current model. Hidden models stay in the list with `hidden: true`.
        models: Vec<ModelInfo>,
        /// The id of the profile's default model, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default_model: Option<String>,
        /// When the Harness's model list was last read, or omitted when Steady has none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_at: Option<Timestamp>,
        /// Set when Steady has no list (with `read_at` omitted), when the latest read failed
        /// (with `read_at` and `models` keeping the last list), or when a generic ACP list
        /// predates a settings change or sign-in (with `read_at` and `models` keeping the last
        /// session's list).
        // Boxed, so that not every response is as large as this one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<Box<ModelListError>>,
    },
    /// The answer to [`RequestBody::Doctor`].
    Doctor {
        /// What Steady found.
        // Boxed, so that not every response is as large as a report.
        report: Box<DoctorReport>,
    },
    /// The answer to [`RequestBody::HoldersList`].
    HoldersList {
        /// The holders that Steady knows, in the order of their ids, and then the orphans.
        holders: Vec<HolderInfo>,
    },
    /// The answer to [`RequestBody::HolderKill`]: the signal was sent.
    HolderKilled,
    /// The answer to [`RequestBody::ProfileSignIn`].
    ProfileSignInStarted {
        /// The sign-in Terminal's id.
        terminal_id: TerminalId,
    },
    /// The answer to [`RequestBody::ProjectList`].
    ProjectList {
        /// Every Project, in the order they were added in.
        projects: Vec<Project>,
    },
    /// The answer to [`RequestBody::ProjectResolve`].
    ProjectResolved {
        /// The Project whose repository owns the directory, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project: Option<Project>,
    },
    /// The answer to [`RequestBody::ProjectAdd`].
    ProjectAdded {
        /// The new Project.
        project: Project,
    },
    /// The answer to [`RequestBody::ProjectClone`].
    ProjectCloned {
        /// The cloned Project.
        project: Project,
    },
    /// The answer to [`RequestBody::ProjectRename`].
    ProjectRenamed {
        /// The Project with its new title.
        project: Project,
    },
    /// The answer to [`RequestBody::ProjectMove`].
    ProjectMoved {
        /// The Project at its new repository path.
        project: Project,
    },
    /// The answer to [`RequestBody::ProjectRemove`].
    ProjectRemoved,
    /// The answer to [`RequestBody::ProjectDelete`].
    ProjectDeleted {
        /// How many Threads were permanently deleted along with the Project.
        deleted_threads: u64,
    },
    /// The answer to [`RequestBody::ProjectTrust`].
    ProjectTrust {
        /// The Project's effective and stored pi project-trust state.
        trust: ProjectTrust,
    },
    /// The answer to [`RequestBody::ProjectSetTrust`].
    ProjectTrustSet {
        /// The Project's effective and stored pi project-trust state after the change.
        trust: ProjectTrust,
    },
    /// The answer to [`RequestBody::ViewActivity`].
    ViewActivityNoted,
    /// The answer to [`RequestBody::ViewClose`].
    ViewClosed,
    /// The answer to [`RequestBody::UsageReport`].
    UsageReport {
        /// The aggregated Cost & tokens report for this Environment.
        // Boxed, so that not every response is as large as a UsageReport.
        report: Box<UsageReport>,
    },
    /// The answer to [`RequestBody::SteadyRestart`], from the Steady that took over.
    SteadyRestarted,
    /// The answer to [`RequestBody::SteadyStop`], sent just before Steady closes connections
    /// with [`CloseReason::StoppedOnRequest`](crate::CloseReason::StoppedOnRequest) and exits.
    SteadyStopping,
    /// The answer to [`RequestBody::PairMint`].
    PairMinted {
        /// The id that names the code from here on, as in [`ResponseBody::DevicesList`].
        code_id: Ulid,
        /// The code. It works once.
        code: PairingCode,
        /// When the code stops working,
        /// [`PAIRING_CODE_LIFETIME`](crate::pairing::PAIRING_CODE_LIFETIME) after it was minted.
        expires_at: Timestamp,
        /// The Environment that the new Device pairs with.
        environment_id: Ulid,
        /// The link that carries all of it. There is none when Steady knows no address that others
        /// can reach it at.
        // Boxed, so that not every response is as large as this one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<Box<PairingLink>>,
    },
    /// The answer to [`RequestBody::DevicesList`].
    DevicesList {
        /// Every paired Device that hasn't been revoked.
        devices: Vec<Device>,
        /// Every pairing code that a new Device can still pair with.
        pairing_codes: Vec<OutstandingPairingCode>,
    },
    /// The answer to [`RequestBody::DeviceRevoke`].
    DeviceRevoked,
    /// The answer to [`RequestBody::PairCodeRevoke`].
    PairCodeRevoked,
    /// The answer to `test_increment`, with the counter's new value. It exists only with
    /// the `test-support` feature.
    #[cfg(feature = "test-support")]
    TestIncremented {
        /// How many times a `test_increment` has been applied, including this one.
        count: u64,
    },
}

/// Why a request failed: a code for programs and a message for people.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct RequestError {
    /// What went wrong.
    pub code: ErrorCode,
    /// What went wrong, for people rather than programs.
    pub message: String,
    /// Structured details for error codes that carry them, such as
    /// [`ErrorCode::BackgroundWorkRunning`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<ErrorDetails>,
}

impl RequestError {
    /// A typed error with no structured details.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    /// A [`ErrorCode::BackgroundWorkRunning`] refusal listing the `background_work` that would
    /// stop.
    pub fn background_work_running(
        message: impl Into<String>,
        background_work: Vec<BackgroundWork>,
    ) -> Self {
        Self {
            code: ErrorCode::BackgroundWorkRunning,
            message: message.into(),
            details: Some(ErrorDetails::BackgroundWorkRunning { background_work }),
        }
    }
}

/// Structured details attached to a [`RequestError`] for error codes that carry them.
///
/// Later work may add variants, so matches outside this crate need a wildcard arm.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorDetails {
    /// Background work that would stop if the request replaced the process now. Carried with
    /// [`ErrorCode::BackgroundWorkRunning`].
    BackgroundWorkRunning {
        /// The Thread's running Background work entries that would stop with the process.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[cfg_attr(
            feature = "ts",
            ts(optional = nullable, as = "Option<Vec<BackgroundWork>>")
        )]
        background_work: Vec<BackgroundWork>,
    },
    /// Details of a kind this build doesn't know.
    #[serde(other)]
    Unknown,
}

/// What went wrong with a request.
///
/// Each feature spec adds its own codes, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorCode {
    /// The request mutates, but carries no `client_request_id`. It wasn't applied.
    MissingClientRequestId,
    /// The request is of a kind this build doesn't know. It wasn't applied.
    UnknownRequest,
    /// A request's encoded frame is larger than
    /// [`MAX_FRAME_LEN`](crate::codec::MAX_FRAME_LEN). The client library answers this itself
    /// instead of sending a frame that no peer may carry.
    RequestTooLarge,
    /// A `subscribe` asks for a stream of a kind this build doesn't know, or one that this
    /// Steady doesn't serve.
    UnknownStream,
    /// The request names a Thread that Steady doesn't have.
    UnknownThread,
    /// The request names a Terminal that Steady doesn't have, as a `subscribe`, a
    /// `terminal_close` or the `split` of a `terminal_open` can.
    UnknownTerminal,
    /// A `subscribe` picks a subscription id that is already in use on this connection.
    SubscriptionIdInUse,
    /// An `unsubscribe` names a subscription that isn't open on this connection, a
    /// `terminal_resize` one that isn't a Terminal's, or a `thread_log_page` one that isn't a
    /// Thread log's.
    UnknownSubscription,
    /// A `thread_log_page`, `thread_fork`, `thread_rewind` or `thread_rewind_before` names an
    /// item that isn't in the Thread log (or, for `thread_log_page`, as far as the subscription has been sent it).
    UnknownItem,
    /// A `thread_fork`, `thread_rewind` or `thread_rewind_before` names an item that exists in
    /// the Thread log but cannot be used as a fork point or rewind target, such as one that was
    /// already rewound or belongs to a Subagent scope, or for `thread_rewind_before` one that is
    /// no message.
    InvalidItem,
    /// A `thread_create`, `terminal_open` or `file_search` has a `cwd` that isn't an absolute path
    /// to a directory (or `file_search` omitted both `project_id` and `cwd`, or failed to list
    /// files).
    InvalidCwd,
    /// A `thread_create` or `thread_fork` has a title that is blank or longer than
    /// [`MAX_TITLE_LEN`].
    InvalidTitle,
    /// A message to a Thread has a text that is blank or longer than [`MAX_MESSAGE_LEN`].
    InvalidMessage,
    /// An `attachment_upload` has a file larger than [`MAX_ATTACHMENT_LEN`]. Nothing was stored.
    AttachmentTooLarge,
    /// An `attachment_upload` has a name that a file can't have, or a message or Draft has more than
    /// [`MAX_MESSAGE_ATTACHMENTS`] files.
    InvalidAttachment,
    /// A request names an Attachment that Steady doesn't have, or no longer has. The client uploads
    /// the file again.
    UnknownAttachment,
    /// Steady couldn't store an uploaded file.
    AttachmentStoreFailed,
    /// A `thread_interrupt` names a Thread that has no Turn to interrupt, or a `thread_stop` one
    /// with nothing to stop.
    ThreadNotWorking,
    /// A message would reach the agent while it waits for the answer to a blocking question. The
    /// client makes it the question's answer, or dismisses the question first.
    QuestionPending,
    /// A message doesn't fit in the Thread's queue, which holds at most what fits in one record of
    /// the Environment index.
    QueueFull,
    /// A request names a message that isn't in the Thread's queue, such as one that has been sent
    /// meanwhile.
    UnknownQueuedMessage,
    /// A `thread_message_withdraw` names an item that is no message to the Thread's agent.
    UnknownMessage,
    /// A `thread_fresh_session`, `thread_rewind` or `thread_fork` (at an unread waiting message)
    /// names a Thread that is working.
    ThreadWorking,
    /// A `thread_create` or `thread_set_options` comes to a Harness profile that can't run a
    /// Thread: it is turned off, its Harness is none that Stead knows, or its binary isn't there.
    /// Or a `profile_sign_in` names one that can't be launched.
    ProfileUnavailable,
    /// A `profile_sign_in` names a profile whose Harness has no TUI that Steady can start, such as
    /// one that Stead only drives over ACP, or whose sign-in method the Harness doesn't have.
    SignInUnsupported,
    /// A `thread_create` or `thread_set_options` comes to a model, effort, model option, access
    /// level or plan mode that the profile's Harness doesn't have. That can be one the Thread has
    /// already, which a switch to another profile would keep. For a model option, the message lists
    /// the valid ones.
    UnsupportedOption,
    /// `steady.toml` has changed since the revision that a `settings_edit` or `settings_replace`
    /// is for. Nothing was written, unless Steady stopped just before it could answer: then the
    /// change can be this request's own. Either way, the client asks for the text again. A
    /// credential that the request had can be in the secret store already.
    SettingsConflict,
    /// Steady would refuse the `steady.toml` that a `settings_edit` or `settings_replace` comes
    /// to, so nothing was written. The message says what is wrong with it, and on which line.
    InvalidSettings,
    /// A `settings_edit` has an edit that can't be made, such as one with an empty key, or one
    /// that needs a table where the file has a value. Nothing was written.
    InvalidSettingsEdit,
    /// A `settings_edit` adds a Harness profile that the file has already, or renames one to it.
    /// Nothing was written.
    ProfileExists,
    /// A `settings_edit` renames or removes a Harness profile that the file doesn't have, and
    /// nothing was written. Or a `thread_create` or `thread_set_options` comes to one that Steady
    /// doesn't have, or a `profile_sign_in` names one.
    UnknownProfile,
    /// A `migration_run` names a Harness whose sessions Steady can't read.
    UnknownHarness,
    /// A `migration_run` was cut short because Steady is stopping. What it had brought in stays,
    /// and the next one goes on from there.
    MigrationStopped,
    /// Steady couldn't read or write `steady.toml`. A credential that the request had can be in
    /// the secret store already.
    SettingsFileFailed,
    /// A `secret_set` has a name or a value that a secret can't have, or a `secret_remove` names
    /// one of Steady's own.
    InvalidSecret,
    /// A `secret_remove` names a secret that isn't in the store.
    UnknownSecret,
    /// Steady couldn't read or write its secret store.
    SecretStoreFailed,
    /// The request names a Project that Steady doesn't have.
    UnknownProject,
    /// A `project_add`, `project_clone` or `project_move` points to a repository that is already
    /// a Project.
    ProjectExists,
    /// A `project_add`, `project_clone`, `project_move` or `file_search` has a path that isn't an
    /// absolute path to a directory (or, for `project_clone`, a valid absolute destination path).
    InvalidProjectPath,
    /// A `project_add`, `project_move`, file-inclusive `thread_rewind`, `thread_diff` or
    /// `file_search` points to a directory that isn't a git repository.
    NotAGitRepository,
    /// A `project_remove` without `force` names a Project that still has Threads.
    ProjectHasThreads,
    /// A `project_delete` was sent without `confirm: true`.
    ConfirmationRequired,
    /// A `project_clone` has a `source` that isn't a valid git URL or `owner/repo` shorthand.
    InvalidCloneSource,
    /// A `project_clone` couldn't clone the repository.
    CloneFailed,
    /// A `steady_restart` has a `path` that is empty or isn't absolute.
    InvalidSteadyPath,
    /// A `steady_restart` names a `steady` that Steady couldn't run. The Steady that
    /// answers is still the old one.
    RestartFailed,
    /// An `approval_answer`, `question_answer` or `question_dismiss` names a request id that
    /// doesn't exist on the Thread.
    UnknownRequestId,
    /// An `approval_answer`, `question_answer` or `question_dismiss` is for a request that was
    /// already answered, dismissed or cancelled. The message says who answered it.
    AlreadyAnswered,
    /// An `approval_answer` or `question_answer` failed validation; the request stays open and
    /// unrecorded.
    InvalidAnswer,
    /// A control request asks for a capability the Thread's running Harness doesn't advertise,
    /// or no Harness process is running.
    UnsupportedCapability,
    /// A Subagent control names a Subagent that isn't known or isn't running on the Thread.
    UnknownSubagent,
    /// A `background_work_stop` names a Background work entry that isn't running on the Thread.
    UnknownBackgroundWork,
    /// A `thread_set_options` (switching profile) or `thread_fresh_session` would stop running
    /// Background work on the Thread's current process, and the request didn't say how to handle
    /// it. [`RequestError::details`] carries [`ErrorDetails::BackgroundWorkRunning`].
    BackgroundWorkRunning,
    /// A `thread_create` has a `workspace` that it can't have: its `cwd` is in no Project, or the
    /// existing Worktree it names isn't one of that Project's. Or a `file_search` gives both
    /// `project_id` and `cwd` for a directory outside that Project.
    InvalidWorkspace,
    /// Steady couldn't make a Worktree for a `thread_create`, such as when its base ref doesn't
    /// exist, or couldn't make a missing one again for a `terminal_open` or `terminal_restart`.
    WorktreeFailed,
    /// A `thread_setup_retry` or `thread_setup_continue` names a Thread whose Worktree setup
    /// hasn't failed.
    SetupNotFailed,
    /// A `thread_resume_now` or `thread_resume_at_reset` names a Thread that isn't waiting for a
    /// usage-limit reset.
    NotWaitingForReset,
    /// A `thread_resume_at_reset` names a Thread whose usage limit carried no reset time.
    NoResetTime,
    /// Steady can't speak to a Terminal's holder, as during M2 to one of an incompatible version,
    /// so the Terminal can't be attached to or restarted.
    TerminalNotAttachable,
    /// A `terminal_restart` names a Terminal that is still running.
    TerminalRunning,
    /// Steady could not start a PTY holder or child process for a Terminal.
    TerminalSpawnFailed,
    /// A `terminal_palette` carries more than 256 ANSI colour entries.
    InvalidPalette,
    /// A `terminal_open` has a `command` that is blank.
    InvalidCommand,
    /// A `terminal_open` has an `input_file` with an invalid name, size over
    /// [`MAX_INPUT_FILE_LEN`](crate::terminal::MAX_INPUT_FILE_LEN), or without a `command`.
    InvalidInputFile,
    /// A `terminal_open` has a `placement` that isn't allowed or doesn't apply to the Thread's
    /// layout (such as a placement on an ephemeral Terminal, none on a non-ephemeral Terminal,
    /// an occupied conversation Pane, splitting the conversation Pane, an unknown Tab, or split
    /// depth exceeded).
    InvalidPlacement,
    /// An `open_items_layout_edit` carries a layout document that failed validation or a
    /// revision above [`MAX_LAYOUT_REVISION`](crate::open_items::MAX_LAYOUT_REVISION).
    InvalidLayout,
    /// An `open_items_layout_edit` tried to add, remove, or change a Tab that isn't a terminal
    /// Tab. Moving such a Tab is allowed.
    NonTerminalTabEdit,
    /// Applying the layout edit or opening the Terminal would push the Project's Open items
    /// Environment index record over
    /// [`MAX_RECORD_LEN`](crate::environment_index::MAX_RECORD_LEN).
    LayoutTooLarge,
    /// The request targets a Thread that exists in the Project but isn't currently open in Open
    /// items.
    ThreadNotOpen,
    /// A `thread_regenerate_title` names a Thread that has no eligible user messages to title.
    NoMessages,
    /// A `thread_link` has a `url` that isn't the page of a pull request or an issue on a forge
    /// that Steady knows.
    InvalidLink,
    /// A file-inclusive `thread_rewind` was refused because another live Thread shares the same
    /// working tree.
    WorkspaceShared,
    /// A file-inclusive Rewind or a Turn diff has no git checkpoint for the target (for
    /// example outside a git repository or when the checkpoint ref is missing).
    CheckpointUnavailable,
    /// A file-inclusive `thread_rewind` failed while restoring working tree files (Steady restored
    /// the working tree from its `pre-rewind` safety ref when possible).
    RewindFailed,
    /// A `thread_diff` names a Turn that doesn't exist in the Thread.
    UnknownTurn,
    /// A `thread_diff` could not compute its patch (for example when no base ref could be
    /// resolved for a branch diff, or git failed).
    DiffFailed,
    /// A `usage_report` carried a `time_zone` that isn't a known IANA time zone.
    InvalidTimeZone,
    /// A `usage_report` had `end < start`, timestamps outside the representable calendar range in
    /// its time zone, or a window spanning more buckets than Steady permits.
    InvalidTimeRange,
    /// A `holder_kill` names a holder that isn't there, or whose child has ended.
    UnknownHolder,
    /// Steady couldn't send a `holder_kill`'s signal.
    HolderKillFailed,
    /// A `device_revoke` names a Device that isn't paired with this Environment.
    UnknownDevice,
    /// A `pair_code_revoke` names a pairing code that isn't outstanding: Steady didn't mint it, or
    /// it can no longer be used anyway.
    UnknownPairingCode,
    /// The paired Device that sent the request was revoked before Steady could apply it.
    DeviceRevoked,
}
