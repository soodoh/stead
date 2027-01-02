//! The TUI as a state machine: the shell, and the View that is open in it.
//!
//! [`App::handle`] takes what happens (client state events, terminal events, new settings and
//! ticks) and returns the [`Effect`]s to carry out. [`App::view`] is the state to draw. Nothing
//! here touches a socket, a file or a terminal, so tests drive it directly.
//!
//! The shell shows what the Environment index says. The app keeps its own copy, which it updates
//! from the client's events in the order they come. A Steady that refuses the index, or whose
//! index has no Threads and Projects, is asked for a `thread_list` instead, and each Thread's
//! directory stands in for its Project.

mod attach;
mod conversation;
mod copy_mode;
pub mod diff;
mod dock;
mod drafts;
pub mod filter_bar;
mod find;
mod index;
mod launch;
mod layout;
mod lifecycle;
mod navigation;
mod needs_you;
mod new_thread;
mod open_thread;
pub mod outline;
mod pace;
pub mod pages;
pub(crate) mod pending;
mod pointer;
mod popover;
mod popup;
mod quit;
mod resize;
mod running_work;
mod settings;
mod sidebar;
mod startup;
mod subagent_view;
mod tabs;
mod terminal;
mod terminal_popup;
mod thread_options;
pub mod welcome;

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEventKind,
};
use ratatui::layout::Size;
use stead_client::{ClientEvent, RequestId};
use stead_protocol::CloseReason;
use stead_protocol::environment_index::{IndexChange, IndexRecord};
use stead_protocol::forge::THREAD_LINKS_RECORD_KIND;
use stead_protocol::handshake::RejectReason;
use stead_protocol::layout::{MoveDirection, SplitDirection, TabId};
use stead_protocol::notification::NotificationClicked;
use stead_protocol::open_items::OPEN_ITEMS_RECORD_KIND;
use stead_protocol::project::ProjectId;
use stead_protocol::request::{
    ErrorCode, FollowUp, Outcome, RequestBody, RequestError, ResponseBody, ViewedObject,
};
use stead_protocol::settings::{SETTINGS_STATUS_KEY, SETTINGS_STATUS_KIND};
use stead_protocol::stream::SubscriptionId;
use stead_protocol::terminal::{
    TERMINAL_RECORD_KIND, TerminalId, TerminalOpenPlacement, TerminalPalette, TerminalSize,
};
use stead_protocol::thread::{
    RunId, THREAD_QUEUE_RECORD_KIND, THREAD_RECORD_KIND, ThreadOptions, WorkspaceStrategy,
};
use stead_protocol::thread_log::{
    ApprovalAnswer, ApprovalDecision, ContentRef, EntryBody, ItemId, ItemKind, Items,
    StoredAttachment, ThreadId, TurnId,
};
use stead_protocol::{Timestamp, Ulid};

use crate::activity::{ActivityTracker, FocusTracker, ViewReport};
use crate::click_routing::{ClickAction, ClickTarget, RoutingContext, route_click};
use crate::composer::{Composer, KnownChips};
use crate::config::{ClientState, Edit, Filters, LoadedConfig, Motion, ProjectKey, Revision, View};
use crate::connect::{EnvironmentEvent, EnvironmentName};
use crate::geometry::{Direction, Pane};
use crate::keymap::{Action, ComposerMode, Context, OptionHint, Pending, Preset, Resolution};
use crate::opener::{LocalImage, resolve_local_image_path};
use crate::render;
use crate::render::conversation::Moving;
use crate::render::folding::{Folds, has_ended};
use crate::render::motion::Pulse;
use crate::render::terminal::ClipboardWrite;
use crate::text::{one_line, printable};
use attach::{Attaching, Listing};
pub use attach::{LocalFile, Media, PathEntry};
pub(crate) use copy_mode::{CopySource, Copying, Mode};
pub(crate) use diff::DiffView;
use diff::{DiffRequestState, DiffTab};
use dock::DockState;
pub(crate) use dock::{
    ApprovalChoice, ApprovalKeys, BannerAction, DockHit, Docked, DockedQuestion, InterruptedBanner,
    ProfilePendingBanner, SetupFailedBanner, UsageLimitBanner, approval_keys,
    approval_offers_always, choice_label, clean_inline, clean_multiline,
    help_group as dock_help_group, thread_context as dock_thread_context,
};
use drafts::Saving;
pub(crate) use find::Find;
pub(crate) use index::{
    Activity, GitStatusRecord, Index, PullRequestCard, PullRequestState, ThreadRecord,
    is_same_or_descendant, trim_trailing_slash,
};
pub use launch::Launch;
use layout::Layouts;
use lifecycle::Lifecycle;
pub(crate) use lifecycle::{
    ArchiveConfirm, CloseAction, CloseThreadDialog, CloseWarnings, DeleteConfirm, REWIND_MODES,
    Recalled, Rewinding,
};
pub(crate) use new_thread::{
    NewThreadChip, NewThreadState, WorkspaceChoice, WorkspaceInputKind, dir_label,
};
pub(crate) use open_thread::TAIL;
use open_thread::{OpenThread, Sought, is_text};
use outline::{Group, Move};
use pace::Pace;
use pages::PageState;
use pages::route::{PageRoute, PageTab};
use pages::usage::Usage;
pub(crate) use pending::{PendingMessage, PendingState};
use pending::{PendingMessages, Way};
pub(crate) use pointer::Hit;
use pointer::{Click, ProgramPress, Selecting};
pub(crate) use popover::{PopoverItem, PopoverKind, PopoverState, PopoverView};
pub use popup::PaletteCommand;
pub(crate) use popup::{
    Choice, PaletteFilter, PaletteState, PickerKind, Popup, item_kind_label, origin_label,
    parse_file_query,
};
pub(crate) use quit::CancelStep;
use resize::{BorderDrag, resize_of};
pub(crate) use running_work::{
    RunningWork, WorkList, WorkQuestion, idle_running, running_note, summary as running_summary,
};
pub use settings::SettingsTab;
pub(crate) use settings::{Cell, Field, Form, Input, Settings};
pub(crate) use sidebar::{Entry, PAGES, Row, Sidebar};
use subagent_view::ComposerKey;
use tabs::AwaitedPane;
pub(crate) use tabs::{CONVERSATION, NEEDS_NEWER, OpenTab};
pub use terminal::Mark;
use terminal::Terminals;
pub(crate) use terminal::{FullScreen, PaneState};
pub use terminal_popup::PopupPlace;
pub(crate) use terminal_popup::TerminalPopup;
pub(crate) use thread_options::{
    CAP_PLAN_MODE, OptionEditor, ThreadOptionField, ThreadOptionHit, ThreadOptionsState,
    access_level_label, default_effort, effort_choices, effort_levels, format_option_value,
    profile_candidates, profile_switch_warnings, supported_access_levels, supports_capability,
    thread_option_fields,
};
use welcome::Welcome;
pub use welcome::{DirEntry, WelcomeStep};

/// The one-time hint about Option-composed characters, by its name in the client state.
const OPTION_HINT: &str = "option_as_alt";

/// How long the hint stays.
const TIP_TIME: Duration = Duration::from_secs(20);

/// The time between ticks while nothing moves.
const IDLE_TICK: Duration = Duration::from_millis(100);

/// The same while something moves: text, a shimmer, or only a slow spinner and timers.
const TEXT_TICK: Duration = Duration::from_millis(33);
const SHIMMER_TICK: Duration = Duration::from_millis(66);
const SLOW_TICK: Duration = Duration::from_millis(200);

/// The message that has the agent carry out the plan it proposed.
const IMPLEMENT: &str = "Implement the plan.";

/// How many lines PageUp and PageDown move a sheet.
const SHEET_PAGE: isize = 10;

/// Something that happens to the app.
#[derive(Clone, Debug)]
pub enum AppInput {
    /// A client state event from an Environment.
    Environment(EnvironmentEvent),
    /// An event from the terminal `stead` itself runs in.
    Tty(Event),
    /// `config.toml` was loaded, or has changed.
    Config {
        /// Its last good version.
        loaded: Box<LoadedConfig>,
        /// What is wrong with the version on disk, on one line.
        error: Option<String>,
        /// The text on disk, good or not.
        text: String,
        /// The revision of that text, which an edit is for.
        revision: Revision,
    },
    /// The terminal `stead` itself runs in has these colours, now or since the start.
    Palette(TerminalPalette),
    /// Time passed, and it is now this late.
    Tick(Timestamp),
}

/// Something the app wants done.
#[derive(Clone, Debug)]
pub enum Effect {
    /// Send this request, then tell the app its id with [`App::requested`].
    Request(RequestBody),
    /// Subscribe to this, then tell the app the id with [`App::subscribed`]. A Thread log starts
    /// at a tail window of its latest items. For a Terminal, that attaches a View.
    Subscribe(Topic),
    /// Load a page of the items before the ones that this subscription holds.
    LoadOlder(SubscriptionId),
    /// End this subscription. For a Terminal's, that detaches the View.
    Unsubscribe(SubscriptionId),
    /// Tell Steady that the View attached to a Terminal under this subscription has this size now.
    ResizeTerminal(SubscriptionId, TerminalSize),
    /// Send these bytes to the program in the Terminal that a View is attached to under this
    /// subscription.
    TerminalInput(SubscriptionId, Vec<u8>),
    /// Make this change to the client state on disk.
    Remember(Memory),
    /// Make these changes to `config.toml`, all or none, then tell the app what came of it with
    /// [`App::configured`].
    Configure {
        /// The version that they are for. Without one, they go on top of whatever the file says.
        base: Option<Revision>,
        /// The changes.
        edits: Vec<Edit>,
    },
    /// Open this web address in the user's browser.
    OpenUrl(String),
    /// Open this local file path in the system's viewer.
    OpenPath(PathBuf),
    /// Inspect metadata and header dimensions for a local markdown image path in place.
    InspectImage(PathBuf),
    /// Scan a local directory for git repositories up to `depth` (1–3) for the welcome wizard.
    ScanProjectRoot {
        /// Correlates the result delivered to [`App::project_root_scanned`].
        request_id: u64,
        /// Directory path (may start with `~`).
        path: String,
        /// Maximum depth to scan (1–3).
        depth: u8,
    },
    /// List immediate subdirectories for the welcome wizard's repository picker.
    ListDirectories {
        /// Correlates the result delivered to [`App::directories_listed`].
        request_id: u64,
        /// Directory path (may start with `~`).
        path: String,
    },
    /// Raise the terminal app after routing a notification click.
    RaiseTerminal {
        /// The `XDG_ACTIVATION_TOKEN` passed by Steady with the click, if any.
        activation_token: Option<String>,
    },
    /// Put this on the user's clipboard.
    Copy(String),
    /// Read the clipboard of the machine that `stead` runs on, then tell the app what is on it
    /// with [`App::clipboard_read`].
    ReadClipboard,
    /// Read the files at the paths of the first of `choices` that has one at each, or else of the
    /// last, then tell the app with [`App::files_read`].
    ReadFiles {
        /// Correlates the result.
        id: u64,
        /// Paths of this machine.
        choices: Vec<Vec<PathBuf>>,
    },
    /// List this directory of this machine, then tell the app with [`App::files_listed`].
    ListFiles(PathBuf),
    /// Put what a program in a Terminal copied on the user's clipboard.
    CopyForProgram(ClipboardWrite),
    /// Start the local Steady, which stopped on request. If that fails, tell the app with
    /// [`App::not_started`].
    StartSteady,
    /// Leave the TUI.
    Exit(Exit),
}

/// A stored Attachment or local file that can be opened in the system's viewer, or copied by path
/// when `stead` runs over SSH.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileTarget {
    /// A file stored by Steady, resolved via `attachment_path`.
    Stored(ContentRef),
    /// A file already on disk at this path.
    Path(PathBuf),
}

/// An openable file entry shown in the conversation file picker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenableFile {
    pub(crate) label: String,
    pub(crate) target: FileTarget,
}

/// What the app subscribes to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Topic {
    /// The Environment index.
    EnvironmentIndex,
    /// This Thread's log.
    ThreadLog(ThreadId),
    /// A View of this Terminal, with its size.
    Terminal(TerminalId, TerminalSize),
}

/// A change to what `stead` remembers on this Device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Memory {
    /// This View was opened in this Project.
    Opened {
        /// The Project.
        project: ProjectKey,
        /// The View.
        view: View,
    },
    /// The group with this name was folded or unfolded.
    Folded {
        /// The group.
        group: String,
        /// Whether it is folded now.
        folded: bool,
    },
    /// This tab of its page was opened.
    Turned(PageTab),
    /// This tab of the Settings View was opened.
    TurnedSettings(SettingsTab),
    /// This is what a page's tab is filtered by now.
    Filtered {
        /// The tab.
        tab: PageTab,
        /// Its filters.
        filters: Filters,
    },
    /// The sidebar was hidden or shown.
    SidebarHidden(bool),
    /// The one-time hint with this name was shown.
    HintShown(String),
    /// The terminal reported that it gained or lost the focus.
    FocusReportSeen,
    /// An Alt chord arrived as one.
    AltChordSeen,
    /// This Pane of a Thread's got the focus.
    PaneFocused {
        /// The Thread.
        thread_id: ThreadId,
        /// The Tab that the Pane is in, or the conversation.
        tab: Option<TabId>,
        /// The Pane.
        pane: Pane,
    },
    /// This Pane of a Thread's covers its Tab from here on, or none does.
    Zoomed {
        /// The Thread.
        thread_id: ThreadId,
        /// The Pane.
        pane: Option<Pane>,
    },
    /// The terminal Pane of this Thread's conversation was put on this side.
    ConversationSide {
        /// The Thread.
        thread_id: ThreadId,
        /// Where the Pane goes from the conversation.
        side: SplitDirection,
    },
    /// This Thread was deleted.
    ThreadGone(ThreadId),
    /// The Suggested reply text was dismissed in this Thread on this Device.
    SuggestionDismissed {
        /// The Thread.
        thread_id: ThreadId,
        /// The dismissed Suggested reply text.
        text: String,
    },
    /// The welcome wizard was finished or skipped on this Device.
    WelcomeDone,
}

impl Memory {
    /// Makes the change.
    pub fn apply(&self, state: &mut ClientState) {
        match self {
            Self::Opened { project, view } => {
                state.last_project = Some(project.clone());
                state.last_views.insert(project.clone(), view.clone());
            }
            Self::Folded { group, folded } => {
                state.folds.insert(group.clone(), *folded);
            }
            Self::Turned(tab) => {
                let page = pages::name(tab.page());
                state.page_tabs.insert(page, tab.name().to_owned());
            }
            Self::TurnedSettings(tab) => tab.turned(state),
            Self::Filtered { tab, filters } if filters.is_empty() => {
                state.page_filters.remove(tab.name());
            }
            Self::Filtered { tab, filters } => {
                let tab = tab.name().to_owned();
                state.page_filters.insert(tab, filters.clone());
            }
            Self::SidebarHidden(hidden) => state.sidebar_hidden = *hidden,
            Self::HintShown(name) => {
                state.hints_shown.insert(name.clone());
            }
            Self::FocusReportSeen => state.focus_reports_seen = true,
            Self::AltChordSeen => state.alt_chords_seen = true,
            Self::PaneFocused {
                thread_id,
                tab,
                pane,
            } => {
                let panes = state.thread_panes.entry(thread_id.clone()).or_default();
                panes.focus(tab.clone(), pane.clone());
            }
            Self::Zoomed { thread_id, pane } => {
                let panes = state.thread_panes.entry(thread_id.clone()).or_default();
                panes.zoomed.clone_from(pane);
            }
            Self::ConversationSide { thread_id, side } => {
                let panes = state.thread_panes.entry(thread_id.clone()).or_default();
                panes.conversation_side = Some(*side);
            }
            Self::ThreadGone(thread_id) => {
                state.thread_panes.remove(thread_id);
                state.dismissed_suggestions.remove(thread_id);
            }
            Self::SuggestionDismissed { thread_id, text } => {
                state
                    .dismissed_suggestions
                    .insert(thread_id.clone(), text.clone());
            }
            Self::WelcomeDone => state.welcome_done = true,
        }
    }
}

/// Why the app is done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Exit {
    /// The user quit.
    Quit,
    /// Steady refused this client, so nothing more will arrive.
    Rejected(RejectReason),
}

/// Where the connection to Steady is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConnectionState {
    Connecting,
    Connected,
    Reconnecting,
    /// Steady said that it stopped on request. It is reconnected to if it comes back, and
    /// started only when the user asks.
    Stopped,
}

/// What the status line says the open Thread is doing. Unlike the protocol's `ThreadState`, it
/// covers what only this client knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThreadStatus {
    /// Its log hasn't arrived yet.
    Opening,
    Idle,
    /// A Turn is running, or is about to.
    Working,
    /// Steady hasn't answered the request to interrupt its Turn yet.
    Interrupting,
}

/// The region that has the focus. Where there isn't room for every region, it is also the one
/// that shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Focus {
    Sidebar,
    Conversation,
    Composer,
    /// The Pending messages above the composer.
    Pending,
    /// A terminal Pane of the open Tab.
    Terminal,
    /// What stands in for the open Tab, whose kind this `stead` doesn't know.
    Placeholder,
    /// A page, such as Needs you.
    Page,
    /// The right panel.
    Panel,
}

/// Something that the open Thread's header shows or hides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Toggle {
    Details,
    /// The conversation's terminal Pane.
    Terminal,
    /// The diff, in the right panel.
    Diff,
}

/// A message in the bottom bar, until the next key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notice {
    pub(crate) text: String,
    pub(crate) kind: NoticeKind,
}

/// How much a [`Notice`] matters. An error and a prompt have to be read, so where the bottom bar
/// is tight, its other parts give way to them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoticeKind {
    Info,
    /// What the next key would do.
    Prompt,
    Error,
}

/// A note over the View that a key doesn't take away.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Tip {
    /// What it is about.
    title: &'static str,
    text: String,
    time_left: Duration,
}

/// Everything there is to draw, which [`render::draw`] takes.
#[derive(Clone, Copy, Debug)]
pub struct ViewState<'a> {
    /// How many rows the screen has.
    pub(crate) screen_height: u16,
    pending_messages: &'a PendingMessages,
    pub(crate) dock: &'a DockState,
    /// The requests that Steady hasn't answered.
    unanswered: &'a BTreeMap<RequestId, RequestBody>,
    /// The user's home directory, if it is known.
    home: Option<&'a str>,
    /// Whether `stead` appears to be running inside an SSH session.
    pub(crate) is_ssh: bool,
    /// What the directory has that "Attach file…" completes a path from.
    pub(crate) listing: &'a Listing,
    pub(crate) connection: ConnectionState,
    pub(crate) environment: &'a EnvironmentName,
    pub(crate) environment_id: Option<Ulid>,
    pub(crate) loaded: &'a LoadedConfig,
    /// What is wrong with the `config.toml` on disk.
    pub(crate) config_error: Option<&'a str>,
    pub(crate) index: &'a Index,
    layouts: &'a Layouts,
    /// The Terminals that show.
    terminals: &'a Terminals,
    /// The open Project, once there is one.
    pub(crate) project: Option<&'a ProjectKey>,
    /// The open View, once there is one.
    pub(crate) view: Option<&'a View>,
    /// The Tab of the open Thread that shows.
    pub(crate) tab: &'a OpenTab,
    pub(crate) focus: Focus,
    /// The Terminal that covers everything else, if one does.
    pub(crate) full_screen: Option<&'a FullScreen>,
    /// The full-screen welcome wizard, if open.
    pub(crate) welcome: Option<&'a Welcome>,
    /// The popup, if one is open.
    pub(crate) terminal_popup: Option<&'a TerminalPopup>,
    /// Where the focused region's keys are looked up.
    pub(crate) context: Context,
    /// What was selected in the sidebar, if anything was.
    selection: Option<&'a Entry>,
    /// Whether the sidebar is hidden where there is room for it.
    pub(crate) sidebar_hidden: bool,
    archived_folded: bool,
    /// What this Device remembers.
    remembered: &'a ClientState,
    /// What each page's tab lists.
    lists: &'a BTreeMap<PageTab, Vec<Group>>,
    /// What the Usage page's Cost & tokens tab has.
    usage: &'a Usage,
    pub(crate) popup: Option<&'a Popup>,
    /// The Environment that scopes the open Thread picker, if any.
    pub(crate) picker_environment: Option<&'a EnvironmentName>,
    pub(crate) palette_commands: &'a [PaletteCommand],
    pub(crate) command_palette: &'a PaletteState,
    pub(crate) settings: &'a Settings,
    /// The note that shows over the View, if one does: what it is about, and what it says.
    pub(crate) tip: Option<(&'a str, &'a str)>,
    /// What the user is doing on the outline page.
    pub(crate) page_state: &'a PageState,
    pub(crate) details: bool,
    /// Whether the right panel is open.
    pub(crate) panel: bool,
    /// State of the reusable diff View shown in the right panel or narrow sheet.
    pub(crate) diff: &'a DiffView,
    pub(crate) status: ThreadStatus,
    pub(crate) items: &'a Items,
    /// Cached metadata for local markdown images in the open Thread.
    local_images: &'a BTreeMap<PathBuf, LocalImage>,
    /// Working directory used to resolve relative local markdown image paths.
    image_cwd: &'a str,
    /// Openable files listed in the open conversation file picker.
    pub(crate) picked_files: &'a [OpenableFile],
    /// How much shows of the text that streams in.
    pub(crate) pace: &'a Pace,
    /// How many lines the conversation is scrolled up from its end.
    pub(crate) scroll: usize,
    pub(crate) folds: &'a Folds,
    /// Whether a page of older items is on its way.
    pub(crate) loading_older: bool,
    /// Whether there may be items before the ones held.
    pub(crate) has_older: bool,
    /// What is being looked for in the conversation, if something is.
    pub(crate) find: Option<&'a Find>,
    /// Copy mode or quick select, if one is on.
    copying: Option<&'a Copying>,
    /// The item that started the Subagent whose View shows, if one does.
    subagent: Option<&'a ItemId>,
    /// The composer that shows, which in a Subagent View is that View's.
    pub(crate) composer: &'a Composer,
    /// Suggested reply shown when the composer is empty.
    pub(crate) suggestion: Option<&'a str>,
    /// The composer's open `/`, `$`, or `@` popover, if any.
    pub(crate) popover: Option<&'a PopoverView>,
    /// Known command, skill, and file names rendered as chips.
    pub(crate) known_chips: &'a KnownChips,
    /// The open Thread's own composer.
    thread_composer: &'a Composer,
    /// The composers of the Threads that aren't open.
    composers: &'a BTreeMap<ThreadId, Composer>,
    /// State for New thread empty-state chips and cached `model_list` results.
    pub(crate) new_thread: &'a NewThreadState,
    /// How many messages Steady hasn't answered yet.
    pub(crate) sending: usize,
    pub(crate) notice: Option<&'a Notice>,
    /// Whether the prefix key was pressed.
    pub(crate) after_prefix: bool,
    /// Whether resize mode is on.
    pub(crate) resizing: bool,
    pub(crate) now: Option<Timestamp>,
}

impl ViewState<'_> {
    /// What the sidebar lists.
    pub(crate) fn sidebar(&self) -> Sidebar {
        Sidebar::new(
            self.index,
            self.project,
            &self.loaded.config.sidebar,
            self.archived_folded,
            |id, thread| self.is_draft(id, thread),
        )
    }

    /// How much moves in the conversation, and where it is in that now.
    pub(crate) fn pulse(&self) -> Pulse {
        let now = self.now.map_or(0, |now| now.unix_millis());
        Pulse {
            motion: self.loaded.config.conversation.motion,
            millis: now.unsigned_abs(),
        }
    }

    /// The open Thread's id.
    pub(crate) fn open_thread(&self) -> Option<&ThreadId> {
        match self.view? {
            View::Thread { thread_id, .. } => Some(thread_id),
            _ => None,
        }
    }

    /// The open Thread's id and index record, if both exist.
    pub(crate) fn open_thread_record(&self) -> Option<(&ThreadId, &ThreadRecord)> {
        let id = self.open_thread()?;
        Some((id, self.index.thread(id)?))
    }

    /// Cached local image metadata for a markdown image destination, if it resolves to a local path.
    pub(crate) fn local_image(&self, dest: &str) -> Option<&LocalImage> {
        let path = resolve_local_image_path(self.image_cwd, dest)?;
        self.local_images.get(&path)
    }

    /// Whether a Thread shows as a Draft: it has unsent text, here or at Steady, or no message.
    pub(crate) fn is_draft(&self, id: &ThreadId, thread: &ThreadRecord) -> bool {
        let composer = if self.open_thread() == Some(id) {
            Some(self.thread_composer)
        } else {
            self.composers.get(id)
        };
        match composer {
            // Its record says a little later what is in it.
            Some(composer) => {
                thread.empty
                    || !composer.draft().trim().is_empty()
                    || !composer.attachments().is_empty()
            }
            None => thread.is_draft(),
        }
    }

    /// What a Thread is doing: what its record says, or for the open one what its log says,
    /// which is newer.
    pub(crate) fn activity(&self, id: &ThreadId, thread: &ThreadRecord) -> Activity {
        let is_open = self.open_thread() == Some(id);
        match (thread.state, self.status) {
            (Activity::Idle, ThreadStatus::Working | ThreadStatus::Interrupting) if is_open => {
                Activity::Working
            }
            (Activity::Working, ThreadStatus::Idle) if is_open => Activity::Idle,
            (state, _) => state,
        }
    }

    /// Whether the main column has a Thread's View, or keeps its place for one that is opening.
    pub(crate) fn is_thread(&self) -> bool {
        matches!(self.view, None | Some(View::Thread { .. }))
    }

    /// The View of a Thread.
    pub(crate) fn view_of(&self, id: &ThreadId) -> View {
        View::Thread {
            environment_id: self
                .environment_id
                .expect("Threads are only known once an Environment is connected"),
            thread_id: id.clone(),
        }
    }

    /// The entry of `sidebar` that is selected: the one the user went to, or else the open View's.
    pub(crate) fn selected(&self, sidebar: &Sidebar) -> Option<Entry> {
        let entries = sidebar.entries(|id| self.view_of(id));
        let open = self.view.cloned().map(Entry::View);
        [self.selection, open.as_ref()]
            .into_iter()
            .flatten()
            .find(|entry| entries.contains(entry))
            .or(entries.first())
            .cloned()
    }

    /// The plan that the agent proposed and that waits for the user, if there is one: the
    /// Thread's last, as long as no Turn runs, the user has neither said anything nor allowed
    /// anything since, and the agent hasn't gone on to work.
    pub(crate) fn proposed_plan(&self) -> Option<&ItemId> {
        if self.status != ThreadStatus::Idle || self.subagent.is_some() {
            return None;
        }
        let items = self.items.as_slice().iter().rev();
        let mut of_thread = items.filter(|it| it.scope.is_none() && it.rewound_by.is_none());
        let last = of_thread.find(|item| {
            let is_allowed = || {
                let answer = item.resolution.as_ref().map(|it| it.answer.clone());
                let answer = answer.map(serde_json::from_value::<ApprovalAnswer>);
                let decision = answer.and_then(Result::ok).map(|it| it.decision);
                let allowed = [ApprovalDecision::AllowOnce, ApprovalDecision::AllowAlways];
                decision.is_some_and(|decision| allowed.contains(&decision))
            };
            match item.kind {
                ItemKind::Plan { .. }
                | ItemKind::UserMessage {
                    withdrawn: false, ..
                }
                | ItemKind::FreshSession
                | ItemKind::ToolCall { .. } => true,
                ItemKind::ApprovalRequest { .. } => is_allowed(),
                _ => false,
            }
        });
        let plan = last.filter(|item| matches!(item.kind, ItemKind::Plan { .. }));
        plan.map(|item| &item.id)
    }

    /// What the open Project is called.
    pub(crate) fn project_name(&self) -> Option<String> {
        Some(match self.project? {
            ProjectKey::All => pages::projects::ALL_PROJECTS_NAME.to_owned(),
            ProjectKey::One { project_id, .. } => self.index.project_name(project_id),
        })
    }

    /// The IANA time zone configured for this client.
    pub(crate) fn time_zone(&self) -> &str {
        &self.usage.time_zone
    }
}

/// The TUI's state.
#[derive(Debug)]
pub struct App {
    cwd: String,
    home: Option<String>,
    is_ssh: bool,
    size: Size,
    environment: EnvironmentName,
    environment_id: Option<Ulid>,
    connection: ConnectionState,
    loaded: LoadedConfig,
    config_error: Option<String>,
    /// What this Device remembers, as of the start and the changes made since.
    state: ClientState,
    index: Index,
    /// Subscriptions that ended on the app side while their trailing events may still sit queued.
    pending_endings: BTreeMap<SubscriptionId, VecDeque<PendingEnd>>,
    /// Monotonic token distinguishing consecutive retirements of the same terminal or thread.
    next_retirement: u64,
    index_subscription: Option<SubscriptionId>,
    /// Whether Steady refused to stream its Environment index.
    index_refused: bool,
    layouts: Layouts,
    awaited_pane: Option<AwaitedPane>,
    terminals: Terminals,
    full_screen: Option<FullScreen>,
    welcome: Option<Welcome>,
    terminal_popup: Option<TerminalPopup>,
    /// Copy mode or quick select, while one is on. What it is on has the focus.
    copying: Option<Copying>,
    /// Whether resize mode is on, in which the keys move the focused Pane's borders.
    resizing: bool,
    /// The border that the mouse holds.
    drag: Option<BorderDrag>,
    /// The buttons of the mouse that a program has.
    program_press: Option<ProgramPress>,
    /// The left button, while it is held on what can be selected.
    selecting: Option<Selecting>,
    /// The last press on what can be selected, which another one may make a double click.
    last_click: Option<Click>,
    /// The colours of the terminal that `stead` runs in, once it has told them.
    palette: Option<TerminalPalette>,
    /// The requests Steady hasn't answered.
    unanswered: BTreeMap<RequestId, RequestBody>,
    /// The open Project, which is chosen once the Threads are known.
    project: Option<ProjectKey>,
    /// The open View. There is none at the start, and none while Steady creates a Thread.
    view: Option<View>,
    /// The request for the new Thread that opens once Steady has answered. Until then its View is
    /// missing, and the composer is already its own.
    awaited: Option<RequestId>,
    /// The View to go back to if Steady doesn't create that Thread.
    left_for_new_thread: Option<View>,
    /// The open Thread, if the View is one.
    thread: Option<OpenThread>,
    /// The open Thread's Tab that shows. Only the conversation's has the composer and the
    /// conversation, so one of those has the focus only there.
    tab: OpenTab,
    /// The Tabs that the open Thread had after the last input, without the conversation's.
    tabs: Vec<TabId>,
    focus: Focus,
    /// Whether the terminal that `stead` runs in has the focus, as far as it tells.
    focus_tracker: FocusTracker,
    /// Debounces `view_activity` and `view_close` updates for the active connection.
    activity: ActivityTracker,
    /// When the app first learned the current time, used as `last_input` before any user input.
    started_at: Option<Timestamp>,
    /// A notification click that arrived before the Environment index was loaded at startup.
    pending_click: Option<NotificationClicked>,
    /// The Environment scoping the open Thread picker, if set by a remote summary click.
    picker_environment: Option<EnvironmentName>,
    selection: Option<Entry>,
    /// The keys of a sequence that isn't complete.
    pending: Pending,
    popup: Option<Popup>,
    palette_commands: Vec<PaletteCommand>,
    command_palette: PaletteState,
    settings: Settings,
    tip: Option<Tip>,
    /// The action whose key asked, just before, to be pressed again to quit, and where that was.
    quit_asked: Option<(Action, Context)>,
    /// The Thread opened last, and the one opened before it.
    recent: [Option<ThreadId>; 2],
    /// What the user does with the open Thread's Pending messages.
    pending_messages: PendingMessages,
    /// Docked questions, approval card state, and status banner state.
    dock: DockState,
    /// What the user is doing on the outline page.
    page_state: PageState,
    /// What each page's tab lists.
    lists: BTreeMap<PageTab, Vec<Group>>,
    /// What the Usage page's Cost & tokens tab has asked for and got.
    usage: Usage,
    /// The tab whose search has changed since it was last remembered.
    unsaved_search: Option<PageTab>,
    /// When the user last pressed a key or used the mouse.
    last_input: Option<Timestamp>,
    details: bool,
    panel: bool,
    diff: DiffView,
    diff_turn_id: Option<TurnId>,
    diff_request: DiffRequestState,
    diff_awaiting_log: bool,
    /// The open Thread's composer. Text written while there is none goes to the next.
    composer: Composer,
    /// The composer's `/`, `$`, and `@` popover state and recognized chip names.
    popover: PopoverState,
    /// The composers of the Subagent Views, by their Thread and the item that started the
    /// Subagent.
    subagent_composers: BTreeMap<ComposerKey, Composer>,
    /// What shows where nothing has been written.
    no_composer: Composer,
    /// The messages written in Subagent Views that Steady hasn't answered, as each was asked and
    /// as it was written.
    subagent_messages: Vec<(RequestBody, ComposerKey, String)>,
    /// The files on their way to be attached.
    attaching: Attaching,
    /// The text left in the composers of other Threads.
    composers: BTreeMap<ThreadId, Composer>,
    /// How far Steady is with saving their text.
    saving: BTreeMap<ThreadId, Saving>,
    /// How long ago the user last typed in the open Thread's composer.
    since_typed: Duration,
    /// The text written for new Threads that the user has left before Steady created them.
    new_composers: BTreeMap<RequestId, Composer>,
    /// The text written for a Thread that Steady didn't create. The next new Thread gets it.
    kept: Composer,
    /// What waits for Steady's answer to a Fork or a Rewind, and the files of sent messages.
    lifecycle: Lifecycle,
    /// State for New thread empty-state chips, workspace switching, and `model_list` choices.
    new_thread: NewThreadState,
    notice: Option<Notice>,
    now: Option<Timestamp>,
    /// Whether what shows may have changed since it was last drawn.
    changed: bool,
    /// What a View that isn't a Thread has for items.
    no_items: Items,
    no_local_images: BTreeMap<PathBuf, LocalImage>,
    picked_files: Vec<OpenableFile>,
    no_pace: Pace,
    no_folds: Folds,
}

impl App {
    /// An app started in `cwd`, an absolute path, on a Device that remembers `state`. It opens
    /// the Project of `cwd`, or else the last one.
    pub fn new(cwd: String, state: ClientState) -> Self {
        Self {
            cwd,
            home: None,
            is_ssh: false,
            size: Size::default(),
            environment: EnvironmentName::Local,
            environment_id: None,
            connection: ConnectionState::Connecting,
            loaded: LoadedConfig::default(),
            config_error: None,
            state,
            index: Index::default(),
            pending_endings: BTreeMap::new(),
            next_retirement: 1,
            index_subscription: None,
            index_refused: false,
            layouts: Layouts::default(),
            awaited_pane: None,
            terminals: Terminals::default(),
            full_screen: None,
            welcome: None,
            terminal_popup: None,
            copying: None,
            resizing: false,
            drag: None,
            program_press: None,
            selecting: None,
            last_click: None,
            palette: None,
            unanswered: BTreeMap::new(),
            project: None,
            view: None,
            awaited: None,
            left_for_new_thread: None,
            thread: None,
            tab: OpenTab::default(),
            tabs: Vec::new(),
            focus: Focus::Composer,
            focus_tracker: FocusTracker::new(),
            activity: ActivityTracker::new(),
            started_at: None,
            pending_click: None,
            picker_environment: None,
            selection: None,
            pending: Pending::default(),
            popup: None,
            palette_commands: popup::default_palette_commands(),
            command_palette: PaletteState::default(),
            settings: Settings::default(),
            tip: None,
            quit_asked: None,
            recent: [None, None],
            pending_messages: PendingMessages::default(),
            dock: DockState::default(),
            page_state: PageState::default(),
            lists: BTreeMap::new(),
            usage: Usage::default(),
            unsaved_search: None,
            last_input: None,
            details: false,
            panel: false,
            diff: DiffView::thread_panel(),
            diff_turn_id: None,
            diff_request: DiffRequestState::None,
            diff_awaiting_log: false,
            composer: Composer::default(),
            popover: PopoverState::default(),
            subagent_composers: BTreeMap::new(),
            no_composer: Composer::default(),
            subagent_messages: Vec::new(),
            attaching: Attaching::default(),
            composers: BTreeMap::new(),
            saving: BTreeMap::new(),
            since_typed: Duration::MAX,
            new_composers: BTreeMap::new(),
            kept: Composer::default(),
            lifecycle: Lifecycle::default(),
            new_thread: NewThreadState::default(),
            notice: None,
            now: None,
            changed: true,
            no_items: Items::new(),
            no_local_images: BTreeMap::new(),
            picked_files: Vec::new(),
            no_pace: Pace::default(),
            no_folds: Folds::default(),
        }
    }

    /// Has `home`, the user's home directory, show as `~`.
    pub fn with_home(mut self, home: Option<String>) -> Self {
        self.home = home;
        self
    }

    /// Tells the app whether `stead` is running over SSH, so opening a file copies its path.
    pub fn with_ssh(mut self, is_ssh: bool) -> Self {
        self.is_ssh = is_ssh;
        self
    }

    /// Has Usage's days and hours be those of `time_zone`, an IANA name. Without it they are UTC's.
    pub fn with_time_zone(mut self, time_zone: String) -> Self {
        self.usage.time_zone = time_zone;
        self
    }

    /// Registers an entry in the Command Palette, replacing any existing entry with the same id.
    pub fn register_palette_command(&mut self, command: PaletteCommand) {
        if let Some(existing) = self
            .palette_commands
            .iter_mut()
            .find(|existing| existing.id == command.id)
        {
            *existing = command;
        } else {
            self.palette_commands.push(command);
        }
        self.changed = true;
    }

    /// What to draw now.
    pub fn view(&self) -> ViewState<'_> {
        let thread = self.thread.as_ref();
        ViewState {
            screen_height: self.size.height,
            pending_messages: &self.pending_messages,
            dock: &self.dock,
            unanswered: &self.unanswered,
            home: self.home.as_deref(),
            is_ssh: self.is_ssh,
            listing: &self.attaching.listing,
            connection: self.connection,
            environment: &self.environment,
            environment_id: self.environment_id,
            loaded: &self.loaded,
            config_error: self.config_error.as_deref(),
            index: &self.index,
            layouts: &self.layouts,
            terminals: &self.terminals,
            project: self.project.as_ref(),
            view: self.view.as_ref(),
            tab: &self.tab,
            focus: self.focus,
            full_screen: self.full_screen.as_ref(),
            welcome: self.welcome.as_ref(),
            terminal_popup: self.terminal_popup.as_ref(),
            context: self.context(),
            selection: self.selection.as_ref(),
            sidebar_hidden: self.state.sidebar_hidden,
            archived_folded: self.is_folded(sidebar::ARCHIVED, true),
            remembered: &self.state,
            lists: &self.lists,
            usage: &self.usage,
            popup: self.popup.as_ref(),
            picker_environment: self.picker_environment.as_ref(),
            palette_commands: &self.palette_commands,
            command_palette: &self.command_palette,
            settings: &self.settings,
            tip: self.tip.as_ref().map(|tip| (tip.title, tip.text.as_str())),
            page_state: &self.page_state,
            details: self.details,
            panel: self.panel,
            diff: &self.diff,
            status: self.status(),
            items: thread.map_or(&self.no_items, |thread| &thread.items),
            local_images: thread.map_or(&self.no_local_images, |thread| &thread.local_images),
            image_cwd: thread.map_or(self.cwd.as_str(), |thread| {
                if thread.image_cwd.is_empty() {
                    self.cwd.as_str()
                } else {
                    thread.image_cwd.as_str()
                }
            }),
            picked_files: &self.picked_files,
            pace: thread.map_or(&self.no_pace, |thread| &thread.pace),
            scroll: thread.map_or(0, |thread| thread.reading().scroll),
            folds: thread.map_or(&self.no_folds, |thread| &thread.reading().folds),
            loading_older: thread.is_some_and(|thread| thread.older.loading),
            has_older: thread
                .is_some_and(|thread| thread.older.possible && thread.subagents.is_empty()),
            find: thread.and_then(|thread| thread.reading().find.as_ref()),
            copying: self.copying.as_ref(),
            subagent: thread
                .and_then(|thread| thread.subagents.last())
                .map(|it| &it.item),
            composer: self.shown_composer(),
            suggestion: self.active_suggestion(),
            popover: self.popover.shown.as_ref(),
            known_chips: &self.popover.known,
            thread_composer: &self.composer,
            composers: &self.composers,
            new_thread: &self.new_thread,
            sending: self.sending(),
            notice: self.notice.as_ref(),
            after_prefix: self.pending.after_prefix(),
            resizing: self.resizing,
            now: self.now,
        }
    }

    /// Whether what shows may have changed since [`drawn`](Self::drawn).
    pub fn needs_draw(&self) -> bool {
        self.changed
    }

    /// Tells the app that its view has been drawn.
    pub fn drawn(&mut self) {
        self.changed = false;
    }

    /// Whether the outer terminal has sent a `CSI ?1004 h` focus report in this run.
    pub fn seen_focus_report(&self) -> bool {
        self.focus_tracker.seen_focus_report()
    }

    /// How long after a tick the next one is due.
    pub fn tick_after(&self) -> Duration {
        let after = match (self.moving(), self.motion()) {
            (None, _) => IDLE_TICK,
            (Some(Moving::Text), Motion::Full) => TEXT_TICK,
            (_, Motion::Full) | (Some(Moving::Text), Motion::Reduced) => SHIMMER_TICK,
            (_, Motion::Reduced | Motion::Off) => SLOW_TICK,
        };
        let is_typing = self.context() == Context::Terminal;
        let held = self.pending.time_left().filter(|_| is_typing);
        let after = held.map_or(after, |left| after.min(left));
        let flush = (self.connection == ConnectionState::Connected)
            .then_some(self.now)
            .flatten()
            .and_then(|now| self.activity.next_flush_delay(&self.open_views(), now));
        flush.map_or(after, |left| after.min(left))
    }

    fn motion(&self) -> Motion {
        self.loaded.config.conversation.motion
    }

    /// What changes on the screen of the open Thread with time alone, if anything does.
    fn moving(&self) -> Option<Moving> {
        let thread = self.thread.as_ref()?;
        let view = self.view();
        let runs = match view.open_subagent() {
            Some(subagent) => !has_ended(subagent.status),
            None => matches!(
                view.status,
                ThreadStatus::Working | ThreadStatus::Interrupting
            ),
        };
        // Most of the time the rest can't move, and then nothing has to be laid out.
        let may_move = thread.pace.any_behind()
            || !runs
                && (thread.pace.any_moves() || thread.lingers() || thread.has_running_subagent());
        let shown = may_move
            .then(|| render::conversation::moving(&view, self.conversation_size()))
            .flatten();
        shown.or(runs.then_some(Moving::Work))
    }

    /// Handles one input, and returns what to do about it, in order.
    pub fn handle(&mut self, input: AppInput) -> Vec<Effect> {
        self.changed |= self.may_show(&input);
        let was_writing = self.is_writing_draft();
        let mut effects = match input {
            AppInput::Environment(event) => {
                self.environment = event.environment;
                self.client_event(event.event)
            }
            AppInput::Tty(event) => {
                if matches!(event, Event::Key(_) | Event::Mouse(_) | Event::Paste(_)) {
                    self.last_input = self.now;
                }
                if is_deliberate(&event)
                    && !self.is_covered()
                    && let Some(thread) = &mut self.thread
                {
                    // Having gone on to something else, the user isn't taken back to it.
                    thread.sought = None;
                    thread.recalling = false;
                }
                if was_writing && matches!(event, Event::Key(_) | Event::Paste(_)) {
                    self.since_typed = Duration::ZERO;
                }
                let mut effects = self.tty_event(event);
                // Any of them may have changed how much of the conversation shows.
                self.clamp_scroll();
                self.hold_or_let_go();
                effects.extend(self.load_older_if_wanted());
                effects.extend(self.go_on_recalling());
                effects
            }
            AppInput::Config {
                loaded,
                error,
                text,
                revision,
            } => {
                // The keys pressed so far may mean something else now, and so may the one that
                // was asked for.
                let held = self.type_held_keys();
                self.pending = Pending::default();
                self.withdraw_quit_question();
                let old_diff = self.loaded.config.diff.clone();
                self.in_place(|app| {
                    app.loaded = *loaded;
                    // Any other gets it with the focus.
                    let subagents = app.subagent_composers.values_mut();
                    let edited = app.pending_messages.composer_mut();
                    for composer in subagents.chain([&mut app.composer]).chain(edited) {
                        composer.set_preset(app.loaded.keymap.preset());
                    }
                    app.dock.set_preset(app.loaded.keymap.preset());
                    if !app.view().pulse().is_smooth()
                        && let Some(thread) = &mut app.thread
                    {
                        thread.pace.catch_up();
                    }
                });
                self.config_error = error;
                self.device_settings_changed(&text, revision);
                let mut effects: Vec<_> = held.into_iter().collect();
                effects.extend(self.diff_config_changed(&old_diff));
                effects
            }
            AppInput::Palette(palette) => self.palette(palette).into_iter().collect(),
            AppInput::Tick(now) => self.tick(now),
        };
        self.say_what_interrupting_ends(&effects);
        self.check_quit_question();
        merge_terminal_effects(&mut effects, self.sync_terminals());
        effects.extend(self.sync_settings());
        effects.extend(self.sync_welcome());
        effects.extend(self.sync_usage());
        if !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Exit(_)))
        {
            effects.extend(self.sync_activity());
        }
        effects.append(&mut self.attaching.queued);
        effects.extend(self.remember_focused_pane());
        self.check_resize_mode();
        self.fit_copy_mode();
        self.sync_dock();
        effects.extend(self.sync_pending());
        effects.extend(self.sync_popover());
        let quits = |it: &Effect| matches!(it, Effect::Exit(_));
        if effects.iter().any(quits) {
            self.put_edit_aside();
            self.keep_unsent();
        }
        self.save_drafts(was_writing, &mut effects);
        // First, since nothing after an exit is carried out.
        effects.splice(..0, self.save_search());
        effects
    }

    /// What a public call does besides what it asked for, as after an input.
    fn after_call(&mut self, mut effects: Vec<Effect>) -> Vec<Effect> {
        self.changed = true;
        merge_terminal_effects(&mut effects, self.sync_terminals());
        effects.extend(self.sync_settings());
        effects.extend(self.sync_activity());
        effects
    }

    /// Whether a Terminal lies over the View, which takes every key but `stead`'s own.
    fn is_covered(&self) -> bool {
        self.full_screen.is_some() || self.terminal_popup.is_some()
    }

    /// Whether what shows may be different after this input.
    fn may_show(&self, input: &AppInput) -> bool {
        match input {
            AppInput::Environment(event) => match &event.event {
                ClientEvent::Response { request_id, .. } => {
                    // Their answers say nothing.
                    let body = self.unanswered.get(request_id);
                    !body.is_some_and(is_quiet)
                }
                // What it does to the screen is known once it is there.
                ClientEvent::ThreadLogEntry { entry, .. } => {
                    let is_text =
                        matches!(&entry.body, EntryBody::Patch { patch, .. } if is_text(patch));
                    !is_text || self.now.is_none()
                }
                _ => true,
            },
            AppInput::Tick(now) => self.moving().is_some() || self.ages_change(*now),
            AppInput::Palette(_) => false,
            AppInput::Tty(_) | AppInput::Config { .. } => true,
        }
    }

    /// Whether how long ago something was shows differently from `now` on.
    fn ages_change(&self, now: Timestamp) -> bool {
        let is_same =
            |then| render::age(Some(then), self.now) == render::age(Some(then), Some(now));
        if !self.index.times().all(is_same) {
            return true;
        }
        let view = self.view();
        if view.quota_changes(now) || view.running_times_change(now) {
            return true;
        }
        if let Some(Docked::UsageLimit(banner)) = view.dock()
            && let Some(ts) = banner.shown_timestamp()
        {
            let mut next = view;
            next.now = Some(now);
            return view.format_reset_time(ts) != next.format_reset_time(ts);
        }
        false
    }

    /// Lets time pass until `now`.
    fn tick(&mut self, now: Timestamp) -> Vec<Effect> {
        self.started_at.get_or_insert(now);
        let before = self.now.replace(now).unwrap_or(now);
        // A clock may have been set back.
        let passed = now.unix_millis() - before.unix_millis();
        let passed = Duration::from_millis(u64::try_from(passed).unwrap_or_default());
        // Behind a popup it can't be read, so its time waits.
        let is_unread = self.popup.is_some() || self.terminal_popup.is_some();
        if let Some(tip) = self.tip.as_mut().filter(|_| !is_unread) {
            tip.time_left = tip.time_left.saturating_sub(passed);
            if tip.time_left.is_zero() {
                self.tip = None;
                self.changed = true;
            }
        }
        let thread = self.thread.as_ref();
        if thread.is_some_and(|it| it.pace.any_moves() || it.lingers()) {
            self.in_place(|app| {
                if let Some(thread) = &mut app.thread {
                    thread.pace.pass(passed);
                    thread.drop_lingering(now);
                }
            });
        }
        self.since_typed = self.since_typed.saturating_add(passed);
        // Behind a Subagent's View its row can't be read, so its time waits.
        if self.subagent_views() == 0 {
            self.changed |= self.pending_messages.tick(passed);
        }
        self.tick_drafts(passed);
        self.welcome_tick();
        let typed = self.hold_keys(passed);
        typed.into_iter().chain(self.mark_read(passed)).collect()
    }

    /// Marks the open Thread as read, once the head of its log has been on the screen for a
    /// moment, so that it reads as read on every Device.
    fn mark_read(&mut self, passed: Duration) -> Option<Effect> {
        // A request made now would only be sent later.
        let is_connected = self.connection == ConnectionState::Connected;
        let shows_head = is_connected && render::shows_head(&self.view(), self.size);
        let thread = self.thread.as_mut()?;
        let seq = thread.tick_read(passed, shows_head)?;
        Some(Effect::Request(RequestBody::ThreadMarkRead {
            thread_id: thread.id.clone(),
            seq,
        }))
    }

    /// Records the id that the request of an [`Effect::Request`] was sent under.
    pub fn requested(&mut self, id: RequestId, body: RequestBody) {
        if matches!(body, RequestBody::ThreadCreate { .. }) {
            self.awaited = Some(id);
        }
        self.new_thread_requested(id, &body);
        self.diff_requested(id, &body);
        self.palette_requested(id, &body);
        self.popover_requested(id, &body);
        self.upload_requested(id, &body);
        self.usage.requested(id, &body);
        self.welcome_requested(id, &body);
        let is_about_pending = pending::is_request(&body);
        self.unanswered.insert(id, body);
        if is_about_pending {
            // The rows show at once what was asked.
            self.follow_selected();
        }
    }

    /// Records the id of the subscription that an [`Effect::Subscribe`] asked for.
    pub fn subscribed(&mut self, topic: &Topic, id: SubscriptionId) {
        if let Some(retired) = self.retire_subscription(id) {
            // The worker can reuse an id without an unsubscribe only after queueing SubscribeFailed.
            self.pending_endings
                .entry(id)
                .or_default()
                .push_back(PendingEnd::SubscribeFailed(retired));
        }
        match topic {
            Topic::EnvironmentIndex => self.index_subscription = Some(id),
            Topic::ThreadLog(thread_id) => {
                if let Some(thread) = &mut self.thread
                    && thread.id == *thread_id
                {
                    thread.subscription = Some(id);
                    thread.retired_subscription = None;
                }
            }
            Topic::Terminal(terminal, size) => self.attached(terminal, *size, id),
        }
    }

    pub(super) fn next_retirement(&mut self) -> u64 {
        let token = self.next_retirement;
        self.next_retirement += 1;
        token
    }

    /// Detaches any live owner of `id` when `ClientSession` reassigns it to a new subscription.
    fn retire_subscription(&mut self, id: SubscriptionId) -> Option<RetiredSubscription> {
        if self.index_subscription == Some(id) {
            self.index_subscription = None;
            return Some(RetiredSubscription::Index);
        }
        if self
            .thread
            .as_ref()
            .is_some_and(|thread| thread.subscription == Some(id))
        {
            let token = self.next_retirement();
            let thread = self.thread.as_mut()?;
            thread.subscription = None;
            thread.retired_subscription = Some(token);
            return Some(RetiredSubscription::Thread(thread.id.clone(), token));
        }
        self.retire_terminal_subscription(id)
            .map(|(terminal, token)| RetiredSubscription::Terminal(terminal, token))
    }

    /// Tells the app that an [`Effect::Remember`] couldn't be carried out, for this reason.
    pub fn not_remembered(&mut self, reason: &str) {
        self.fail(format!("client-state.json can't be written: {reason}"));
    }

    /// Tells the app that an [`Effect::Copy`] couldn't be carried out, for this reason.
    pub fn not_copied(&mut self, reason: &str) {
        self.fail(format!("The clipboard can't be written: {reason}"));
    }

    /// Tells the app that an [`Effect::OpenUrl`] couldn't be carried out, for this reason.
    pub fn not_opened(&mut self, reason: &str) {
        self.fail(format!("The browser can't be opened: {reason}"));
    }

    /// Tells the app that an [`Effect::OpenPath`] couldn't be carried out, for this reason.
    pub fn path_not_opened(&mut self, reason: &str) {
        self.fail(format!("The file can't be opened: {reason}"));
    }

    /// Stores the result of an [`Effect::InspectImage`] probe for the open Thread.
    pub fn local_image_inspected(&mut self, path: PathBuf, image: LocalImage) {
        if let Some(thread) = &mut self.thread
            && thread.local_images.get(&path) != Some(&image)
        {
            thread.local_images.insert(path, image);
            self.changed = true;
        }
    }

    /// Opens a stored Attachment or local file path in the system's viewer. When `stead` runs over
    /// SSH, copies its path instead and tells the user. Reusable for conversation lines and
    /// composer chips alike.
    pub fn open_file(&mut self, target: FileTarget) -> Effect {
        match target {
            FileTarget::Stored(content_ref) => {
                Effect::Request(RequestBody::AttachmentPath { content_ref })
            }
            FileTarget::Path(path) => self.open_local_path(&path),
        }
    }

    /// Opens `path` in the system's viewer, or copies its path when running over SSH. Relative
    /// paths resolve against the open Thread's `cwd` (falling back to `stead`'s launch `cwd`).
    pub(crate) fn open_local_path(&mut self, path: &Path) -> Effect {
        let resolved = if path.is_relative() {
            let cwd = self
                .thread
                .as_ref()
                .map(|thread| thread.id.clone())
                .map(|id| self.thread_image_cwd(&id))
                .unwrap_or_else(|| self.cwd.clone());
            Path::new(&cwd).join(path)
        } else {
            path.to_path_buf()
        };
        let shown = resolved.to_string_lossy().into_owned();
        if self.is_ssh {
            self.inform(format!("Over SSH, copied {shown}"));
            Effect::Copy(printable(&shown))
        } else {
            Effect::OpenPath(resolved)
        }
    }

    /// Tells the app that an [`Effect::StartSteady`] couldn't be carried out, for this reason.
    pub fn not_started(&mut self, reason: &str) {
        // Steady may have come back by other means meanwhile.
        if self.connection != ConnectionState::Connected {
            self.connection = ConnectionState::Stopped;
        }
        self.fail(format!("Steady wasn't started: {reason}"));
        self.changed = true;
    }

    /// Asks for the Steady that stopped on request to be started.
    fn start_steady(&mut self) -> Vec<Effect> {
        if self.connection != ConnectionState::Stopped {
            return Vec::new();
        }
        self.connection = ConnectionState::Reconnecting;
        vec![Effect::StartSteady]
    }

    /// Ends `id` and drops any queued events for it until the ending event arrives.
    pub(super) fn unsubscribe(&mut self, id: SubscriptionId) -> Effect {
        self.pending_endings
            .entry(id)
            .or_default()
            .push_back(PendingEnd::Unsubscribe);
        Effect::Unsubscribe(id)
    }

    /// Consumes `event` when `subscription_id` has an earlier ending still queued.
    fn take_stale_event<'a>(
        &mut self,
        subscription_id: SubscriptionId,
        event: &'a ClientEvent,
    ) -> StaleEvent<'a> {
        let Some(endings) = self.pending_endings.get_mut(&subscription_id) else {
            return StaleEvent::NotStale;
        };
        let error = match (endings.front(), event) {
            (
                Some(PendingEnd::Unsubscribe),
                ClientEvent::Unsubscribed { .. } | ClientEvent::UnsubscribeFailed { .. },
            ) => None,
            (Some(PendingEnd::SubscribeFailed(_)), ClientEvent::SubscribeFailed { error, .. }) => {
                Some(error)
            }
            _ => return StaleEvent::Dropped,
        };
        let ended = endings.pop_front();
        if endings.is_empty() {
            self.pending_endings.remove(&subscription_id);
        }
        if let (Some(PendingEnd::SubscribeFailed(owner)), Some(error)) = (ended, error) {
            StaleEvent::RetiredRefusal(owner, error)
        } else {
            StaleEvent::Dropped
        }
    }

    fn client_event(&mut self, event: ClientEvent) -> Vec<Effect> {
        if let Some(subscription_id) = subscription_of(&event) {
            match self.take_stale_event(subscription_id, &event) {
                StaleEvent::NotStale => {}
                StaleEvent::Dropped => return Vec::new(),
                StaleEvent::RetiredRefusal(owner, error) => {
                    return self.handle_retired_refusal(owner, error);
                }
            }
        }
        match event {
            ClientEvent::Connected { environment_id } => {
                let first = self.connection == ConnectionState::Connecting;
                self.connection = ConnectionState::Connected;
                self.environment_id = Some(environment_id);
                self.activity.on_reconnect();
                let mut effects: Vec<_> = self.send_palette().into_iter().collect();
                self.forget_refusals();
                self.forget_settings_failure();
                self.welcome_connected();
                // The Steady that answers now may be a newer one, which has an index.
                if first || std::mem::take(&mut self.index_refused) {
                    effects.push(Effect::Subscribe(Topic::EnvironmentIndex));
                }
                return effects;
            }
            ClientEvent::Closed {
                reason: CloseReason::StoppedOnRequest,
            } => self.connection = ConnectionState::Stopped,
            ClientEvent::Disconnected => {
                if self.connection != ConnectionState::Stopped {
                    self.connection = ConnectionState::Reconnecting;
                }
                self.activity.on_disconnect();
                self.unanswered.retain(|_, body| {
                    !matches!(
                        body,
                        RequestBody::ViewActivity { .. } | RequestBody::ViewClose { .. }
                    )
                });
                self.drafts_cut_off();
            }
            ClientEvent::NotificationClicked { click } => {
                let Some(environment_id) = self.environment_id.filter(|_| self.project.is_some())
                else {
                    self.pending_click = Some(click);
                    return Vec::new();
                };
                return self.handle_notification_click(click, environment_id, false);
            }
            ClientEvent::Rejected { reason } => return vec![Effect::Exit(Exit::Rejected(reason))],
            ClientEvent::Response {
                request_id,
                outcome,
            } => {
                if let Some(body) = self.unanswered.remove(&request_id) {
                    return self.answered(request_id, body, outcome);
                }
            }
            ClientEvent::EnvironmentIndexSnapshot {
                subscription_id,
                records,
                ..
            } => {
                if self.index_subscription != Some(subscription_id) {
                    return Vec::new();
                }
                let status = records.get(SETTINGS_STATUS_KIND, SETTINGS_STATUS_KEY);
                self.settings_status_changed(status);
                self.change_threads(|app| {
                    app.in_place(|app| {
                        app.index.replace(&records);
                        app.layouts_changed(true);
                    });
                });
                self.terminals_changed(None);
                if !self.index.is_live() {
                    if self.welcome.is_some() {
                        return self.welcome_index_changed();
                    }
                    return vec![Effect::Request(RequestBody::ThreadList)];
                }
                return self.index_changed();
            }
            ClientEvent::EnvironmentIndexChange {
                subscription_id,
                change,
                ..
            } => {
                if self.index_subscription != Some(subscription_id) {
                    return Vec::new();
                }
                let (IndexChange::Upsert {
                    record: IndexRecord { kind, .. },
                }
                | IndexChange::Delete { kind, .. }) = &change;
                if kind == OPEN_ITEMS_RECORD_KIND {
                    self.in_place(|app| {
                        app.index.apply(&change);
                        app.layouts_changed(false);
                    });
                } else if let IndexChange::Upsert { record } = &change
                    && kind == THREAD_RECORD_KIND
                {
                    let id = ThreadId::new(&record.key);
                    self.in_place(|app| app.change_thread(&id, |index| index.apply(&change)));
                } else if [THREAD_LINKS_RECORD_KIND, THREAD_QUEUE_RECORD_KIND]
                    .contains(&kind.as_str())
                {
                    // Its cards are in the conversation, or its rows leave that less room.
                    self.in_place(|app| app.index.apply(&change));
                } else {
                    self.index.apply(&change);
                }
                if kind == SETTINGS_STATUS_KIND {
                    self.settings_status_changed(match &change {
                        IndexChange::Upsert { record } => Some(&record.value),
                        IndexChange::Delete { .. } => None,
                    });
                }
                self.terminals_changed(match &change {
                    IndexChange::Upsert { record } if record.kind == TERMINAL_RECORD_KIND => {
                        Some(TerminalId::new(&record.key))
                    }
                    _ => None,
                });
                let mut effects = Vec::new();
                if let IndexChange::Delete { kind, key } = &change
                    && kind == THREAD_RECORD_KIND
                    && let id = ThreadId::new(key)
                {
                    self.popover.forget_thread(&id);
                    self.dock.forget_thread(&id);
                    self.forget_new_thread(&id);
                    if self.popup.as_ref().and_then(Popup::target_thread) == Some(&id) {
                        self.close_popup();
                    }
                    if self.state.thread_panes.contains_key(&id)
                        || self.state.dismissed_suggestions.contains_key(&id)
                    {
                        effects.push(self.remember(Memory::ThreadGone(id)));
                    }
                }
                // Until the first `thread_list` is answered, there is nothing to choose from,
                // unless the welcome wizard is waiting on a sign-in Terminal ending.
                if self.project.is_some() || self.welcome.is_some() {
                    effects.extend(self.index_changed());
                }
                return effects;
            }
            ClientEvent::ThreadLogSnapshot {
                subscription_id,
                items,
                cursor,
            } => {
                if self.subscriber(subscription_id).is_some() {
                    let views = self.subagent_views();
                    self.in_place(|app| {
                        if let Some(thread) = &mut app.thread {
                            thread.replace(items, cursor.seq);
                        }
                    });
                    if self.subagent_views() < views {
                        self.lose_subagent_view();
                    }
                    let mut effects: Vec<_> = self.load_missing_starts().into_iter().collect();
                    effects.extend(self.refresh_local_images());
                    effects.extend(self.go_to_sought());
                    effects.extend(self.go_on_recalling());
                    effects.extend(self.diff_thread_loaded());
                    effects.extend(self.go_on_forking());
                    return effects;
                }
            }
            ClientEvent::ThreadLogPage {
                subscription_id,
                items,
                has_older,
            } => {
                if self.subscriber(subscription_id).is_some() {
                    self.in_place(|app| app.put_before(items, has_older));
                    self.keep_cursor_on_screen();
                    let mut effects: Vec<_> = self.go_on_seeking().into_iter().collect();
                    effects.extend(self.refresh_local_images());
                    effects.extend(self.load_missing_starts());
                    effects.extend(self.go_to_sought());
                    effects.extend(self.go_on_recalling());
                    effects.extend(self.go_on_forking());
                    return effects;
                }
            }
            ClientEvent::ThreadLogPageFailed {
                subscription_id,
                error,
            } => {
                if let Some(thread) = self.subscriber(subscription_id) {
                    thread.older.loading = false;
                    thread.recalling = false;
                    thread.stop_seeking();
                    self.give_up_forking();
                    self.fail(format!("Earlier items can't be loaded: {}", error.message));
                }
            }
            ClientEvent::ThreadLogEntry {
                subscription_id,
                entry,
                cursor,
            } => {
                if self.subscriber(subscription_id).is_some() {
                    // Only a new item of a Subagent's can have a start that isn't held, and
                    // text streams in too fast to look on every entry.
                    let is_scoped =
                        matches!(&entry.body, EntryBody::Create { item } if item.scope.is_some());
                    let smooth = self.view().pulse().is_smooth();
                    self.in_place(|app| {
                        if let Some(thread) = &mut app.thread {
                            thread.head = cursor.seq;
                            thread.fold(&entry, app.now, smooth);
                        }
                    });
                    // Smooth text shows with the next tick, at its own pace.
                    self.changed |= !smooth && self.moving().is_some();
                    let mut effects = self.inspect_entry_images(&entry);
                    if is_scoped {
                        effects.extend(self.load_missing_starts());
                    }
                    return effects;
                }
            }
            ClientEvent::TerminalAttached {
                subscription_id,
                size,
                snapshot,
            }
            | ClientEvent::TerminalResync {
                subscription_id,
                size,
                snapshot,
            } => self.mirror(subscription_id, size, &snapshot),
            ClientEvent::TerminalOutput {
                subscription_id,
                bytes,
            } => return self.terminal_output(subscription_id, &bytes),
            ClientEvent::SubscribeFailed {
                subscription_id,
                error,
            } => {
                if self.attach_refused(subscription_id, &error) {
                    return Vec::new();
                }
                if self.index_subscription == Some(subscription_id) {
                    return self.refuse_index();
                }
                if self.subscriber(subscription_id).is_some() {
                    return self.refuse_thread(&error);
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn refuse_index(&mut self) -> Vec<Effect> {
        self.index_subscription = None;
        self.index_refused = true;
        vec![Effect::Request(RequestBody::ThreadList)]
    }

    fn refuse_thread(&mut self, error: &RequestError) -> Vec<Effect> {
        if let Some(thread) = &mut self.thread {
            thread.subscription = None;
        }
        let effects = self.go_to(View::NeedsYou);
        self.fail(error.message.clone());
        effects
    }

    /// Applies a queued `SubscribeFailed` to the retired owner that lost its subscription id
    /// before the refusal was drained, without affecting the new owner of that id.
    fn handle_retired_refusal(
        &mut self,
        owner: RetiredSubscription,
        error: &RequestError,
    ) -> Vec<Effect> {
        match owner {
            RetiredSubscription::Index => {
                if self.index_subscription.is_none() && !self.index_refused {
                    return self.refuse_index();
                }
            }
            RetiredSubscription::Thread(thread_id, token) => {
                if self.thread.as_ref().is_some_and(|thread| {
                    thread.id == thread_id
                        && thread.subscription.is_none()
                        && thread.retired_subscription == Some(token)
                }) {
                    return self.refuse_thread(error);
                }
            }
            RetiredSubscription::Terminal(terminal_id, token) => {
                self.refuse_retired_terminal(&terminal_id, token, error);
            }
        }
        Vec::new()
    }

    /// The open Thread, if this is the subscription to its log.
    fn subscriber(&mut self, id: SubscriptionId) -> Option<&mut OpenThread> {
        let thread = self.thread.as_mut()?;
        (thread.subscription == Some(id)).then_some(thread)
    }

    /// Takes Steady's answer to the request with this body.
    fn answered(
        &mut self,
        request_id: RequestId,
        body: RequestBody,
        outcome: Outcome,
    ) -> Vec<Effect> {
        let written = self.subagent_messages.iter();
        let written = written
            .map(|(sent, ..)| sent)
            .position(|sent| *sent == body);
        let Some(outcome) = self.lifecycle_answered(&body, outcome) else {
            return self.lifecycle_effects();
        };
        if let Some(at) = written {
            let (_, view, text) = self.subagent_messages.remove(at);
            if let Outcome::Error(error) = outcome {
                let known = self.compute_known_chips_for(&view.0, true);
                let composer = self.subagent_composers.entry(view).or_default();
                composer.restore(&text);
                composer.recognize_chips(&known, false);
                self.fail(error.message);
                return Vec::new();
            }
        }
        if let Outcome::Error(error) = &outcome
            && self.ask_about_work(&body, error)
        {
            return Vec::new();
        }
        if let Some(effects) = self.welcome_intercept_answer(request_id, &body, &outcome) {
            return effects;
        }
        if settings::is_request(&body) {
            let is_text = matches!(body, RequestBody::SettingsText);
            let mut effects = self.settings_answered(body.clone(), outcome.clone());
            self.welcome_shared_answered(&body, &outcome);
            if is_text {
                effects.extend(self.send_undecided());
            }
            return effects;
        }
        if pending::is_request(&body) {
            return self.pending_answered(body, outcome);
        }
        if dock::is_request(&body) {
            return self.dock_answered(body, outcome);
        }
        if matches!(body, RequestBody::UsageReport(_)) {
            self.usage.answered(request_id, outcome);
            return Vec::new();
        }
        if let RequestBody::ModelList { profile, .. } = body {
            self.new_thread_model_list_answered(request_id, profile, outcome);
            return Vec::new();
        }
        if matches!(
            body,
            RequestBody::ProjectAdd { .. } | RequestBody::ProjectClone { .. }
        ) && let Some(effects) = self.new_thread_project_answered(request_id, outcome.clone())
        {
            return effects;
        }
        match (body, outcome) {
            (RequestBody::AttachmentUpload { name, .. }, outcome) => {
                self.uploaded(request_id, &name, outcome);
                Vec::new()
            }
            (
                RequestBody::AttachmentPath { .. },
                Outcome::Result(ResponseBody::AttachmentPath { path }),
            ) => vec![self.open_local_path(Path::new(&path))],
            (RequestBody::ThreadList, Outcome::Result(ResponseBody::ThreadList { threads })) => {
                self.index.list(threads);
                self.index_changed()
            }
            (
                RequestBody::ThreadCreate { cwd, .. },
                Outcome::Result(ResponseBody::ThreadCreated { thread }),
            ) => {
                let id = thread.id.clone();
                // The user may have gone to another Project since it was asked for.
                let project_id = self.index.project_at(&cwd).map(|(id, _)| id);
                let project = self.project_with(project_id);
                self.index.created(*thread, Some(&project));
                let switch = self.take_workspace_switch(request_id);
                if self.awaited != Some(request_id) {
                    // The user has gone somewhere else meanwhile, and may be typing there.
                    if let Some(written) = self.new_composers.remove(&request_id) {
                        add_before(self.composer_of(id.clone()), written);
                    }
                    if let Some(switch) = switch {
                        return self
                            .finish_workspace_switch(switch, &id)
                            .into_iter()
                            .collect();
                    }
                    self.inform("The new Thread is in the sidebar".to_owned());
                    return Vec::new();
                }
                self.awaited = None;
                let view = self.view().view_of(&id);
                let mut effects = self.show(view);
                if let Some(switch) = switch {
                    effects.extend(self.finish_workspace_switch(switch, &id));
                }
                effects
            }
            (
                RequestBody::ThreadSend { thread_id, .. }
                | RequestBody::ThreadInterruptAndSend { thread_id, .. },
                Outcome::Result(result),
            ) => {
                self.index.sent(&thread_id);
                if let ResponseBody::ThreadSent {
                    queued: true,
                    item_id,
                } = result
                {
                    self.pending_messages.queued(item_id);
                    // It isn't in the conversation until it is sent.
                    self.inform("Queued until the Turn ends".to_owned());
                }
                Vec::new()
            }
            (RequestBody::OpenItemsLayoutEdit { thread_id, .. }, outcome) => {
                self.layout_answered(&thread_id, outcome)
            }
            (RequestBody::ThreadDiff { .. }, outcome) => {
                self.diff_answered(request_id, outcome);
                Vec::new()
            }
            (RequestBody::FileSearch { .. }, outcome) if self.popover_is_in_flight(request_id) => {
                self.popover_answered(request_id, outcome);
                Vec::new()
            }
            (
                RequestBody::ThreadSearch { .. }
                | RequestBody::FileSearch { .. }
                | RequestBody::DirectorySuggest { .. },
                outcome,
            ) => {
                self.palette_answered(request_id, outcome);
                Vec::new()
            }
            (RequestBody::ThreadPin { .. }, Outcome::Result(ResponseBody::ThreadPinned)) => {
                self.inform("Pinned the Thread".to_owned());
                Vec::new()
            }
            (RequestBody::ThreadUnpin { .. }, Outcome::Result(ResponseBody::ThreadUnpinned)) => {
                self.inform("Unpinned the Thread".to_owned());
                Vec::new()
            }
            (RequestBody::ThreadRename { .. }, Outcome::Result(ResponseBody::ThreadRenamed)) => {
                self.inform("Renamed the Thread".to_owned());
                Vec::new()
            }
            (
                RequestBody::ThreadRegenerateTitle { .. },
                Outcome::Result(ResponseBody::ThreadTitleRegenerateRequested),
            ) => {
                self.inform("Regenerating the Thread title".to_owned());
                Vec::new()
            }
            (
                RequestBody::ThreadArchive { thread_id },
                Outcome::Result(ResponseBody::ThreadArchived),
            ) => self.thread_archived(&thread_id),
            (
                RequestBody::ThreadUnarchive { .. },
                Outcome::Result(ResponseBody::ThreadUnarchived),
            ) => {
                self.inform("Unarchived the Thread".to_owned());
                Vec::new()
            }
            (
                RequestBody::ThreadDelete { thread_id, .. },
                Outcome::Result(ResponseBody::ThreadDeleted),
            ) => {
                self.thread_deleted(&thread_id);
                Vec::new()
            }
            (RequestBody::TerminalOpen(open), outcome) if open.ephemeral => {
                self.popup_answered(open, outcome).into_iter().collect()
            }
            // One with a command of its own is no stand-in for another Device's shell.
            (RequestBody::TerminalOpen(open), Outcome::Error(error))
                if let Some(id) = open.thread_id.clone()
                    && open.command.is_none()
                    && open.placement == Some(TerminalOpenPlacement::ConversationPane) =>
            {
                self.pane_refused(&id, error)
            }
            (RequestBody::TerminalOpen(open), outcome) => {
                self.terminal_opened(open, outcome).into_iter().collect()
            }
            (
                RequestBody::ThreadSetDraft {
                    thread_id, text, ..
                },
                outcome,
            ) => {
                let text = text.unwrap_or_default();
                match outcome {
                    Outcome::Result(_) => self.draft_saved(&thread_id, &text),
                    Outcome::Error(error) => self.draft_refused(thread_id, text, error),
                }
                Vec::new()
            }
            (body, _) if is_quiet(&body) => Vec::new(),
            (_, Outcome::Result(_)) => Vec::new(),
            (
                RequestBody::ThreadSend {
                    thread_id, text, ..
                }
                | RequestBody::ThreadInterruptAndSend {
                    thread_id, text, ..
                },
                Outcome::Error(error),
            ) => {
                if let Some(thread) = self.thread.as_mut().filter(|it| it.id == thread_id) {
                    thread.forget_sent(&text);
                }
                self.restore_in(thread_id, &text);
                self.fail(error.message);
                Vec::new()
            }
            (RequestBody::ThreadFreshSession { thread_id, .. }, Outcome::Error(error)) => {
                self.restore_in(thread_id, "/clear");
                self.fail(error.message);
                Vec::new()
            }
            // A Turn that has ended meanwhile is what the user wanted, and the log says that it
            // has.
            (
                RequestBody::ThreadInterrupt { .. },
                Outcome::Error(RequestError {
                    code: ErrorCode::ThreadNotWorking,
                    ..
                }),
            ) => Vec::new(),
            // So has a Terminal that the user wanted closed.
            (
                RequestBody::TerminalClose { .. },
                Outcome::Error(RequestError {
                    code: ErrorCode::UnknownTerminal,
                    ..
                }),
            ) => Vec::new(),
            (RequestBody::ThreadCreate { .. }, Outcome::Error(error)) => {
                let _ = self.take_workspace_switch(request_id);
                let (written, effects) = if self.awaited == Some(request_id) {
                    self.awaited = None;
                    let written = std::mem::take(&mut self.composer);
                    let back = self.left_for_new_thread.take();
                    // The user didn't choose to go back, so it isn't remembered.
                    let effects = self.go_to(back.unwrap_or(View::NeedsYou));
                    (written, effects)
                } else {
                    let written = self.new_composers.remove(&request_id);
                    (written.unwrap_or_default(), Vec::new())
                };
                let mut message = error.message;
                if !written.text().is_empty() {
                    let earlier = std::mem::replace(&mut self.kept, written);
                    add_before(&mut self.kept, earlier);
                    message.push_str(" (the next new Thread gets your text)");
                }
                self.fail(message);
                effects
            }
            // The start waits for the list. Without it, the shell still opens somewhere.
            (RequestBody::ThreadList, Outcome::Error(error))
                if self.project.is_none() && self.welcome.is_none() =>
            {
                self.project = Some(ProjectKey::All);
                let effects = if self.view.is_none() {
                    self.go_to(View::NeedsYou)
                } else {
                    Vec::new()
                };
                self.fail(error.message);
                effects
            }
            (_, Outcome::Error(error)) => {
                self.fail(error.message);
                Vec::new()
            }
        }
    }

    /// Gets the composer that shows ready to be written in.
    fn start_composer(&mut self) {
        let preset = self.loaded.keymap.preset();
        self.composer_mut().start(preset);
    }

    /// The composer of a Thread, open or not.
    fn composer_of(&mut self, id: ThreadId) -> &mut Composer {
        if self.view().open_thread() == Some(&id) {
            &mut self.composer
        } else {
            let composer = self.closed_composer(&id);
            self.composers.entry(id).or_insert(composer)
        }
    }

    /// Says something that is too long for a notice, in a note that wraps.
    fn explain(&mut self, title: &'static str, text: String) {
        self.tip = Some(Tip {
            title,
            text,
            time_left: TIP_TIME,
        });
    }

    fn fail(&mut self, text: String) {
        self.notify(NoticeKind::Error, text);
    }

    fn inform(&mut self, text: String) {
        self.notify(NoticeKind::Info, text);
    }

    fn ask(&mut self, text: String) {
        self.notify(NoticeKind::Prompt, text);
    }

    fn notify(&mut self, kind: NoticeKind, text: String) {
        // Once another message takes a question's place, the next press doesn't answer it.
        if kind != NoticeKind::Prompt {
            self.quit_asked = None;
        }
        self.notice = Some(Notice { text, kind });
        // An effect that fails says so after the input that asked for it.
        self.changed = true;
    }

    /// Opens a Project once the Threads are known, and afterwards leaves what is gone.
    fn index_changed(&mut self) -> Vec<Effect> {
        if self.welcome.is_some() {
            return self.welcome_index_changed();
        }
        let Some(project) = &self.project else {
            return self.start();
        };
        if let ProjectKey::One { project_id, .. } = project
            && !self.index.has_project(project_id)
        {
            self.project = Some(self.project_of_open_thread());
        }
        let is_gone = |id| self.index.thread(id).is_none();
        if self.view().open_thread().is_some_and(is_gone) {
            // What the user is writing belongs to no Thread now. It mustn't be sent to another by
            // the next Enter, so none gets the focus, and it waits for the one opened next.
            self.leave_pending();
            let composer = std::mem::take(&mut self.composer);
            let effects = self.go_to(View::NeedsYou);
            let notice = if composer.text().is_empty() {
                "The Thread was deleted"
            } else {
                "The Thread was deleted; the next one you open gets your text"
            };
            self.composer = composer;
            self.inform(notice.to_owned());
            return effects;
        }
        if let Some(thread) = &self.thread {
            let cwd = self.thread_image_cwd(&thread.id);
            if cwd != thread.image_cwd {
                return self.refresh_local_images();
            }
        }
        Vec::new()
    }

    /// The Project of the open Thread, or All Projects.
    fn project_of_open_thread(&self) -> ProjectKey {
        let open = self.view().open_thread().and_then(|id| {
            let project_id = self.index.project_id(self.index.thread(id)?)?;
            self.index
                .has_project(project_id)
                .then_some(ProjectKey::One {
                    environment_id: self.environment_id?,
                    project_id: project_id.to_owned(),
                })
        });
        open.unwrap_or(ProjectKey::All)
    }

    /// Opens what `stead` starts on, prioritizing any pending notification click from Steady ahead
    /// of normal startup rules.
    fn start(&mut self) -> Vec<Effect> {
        let Some(environment_id) = self.environment_id else {
            return Vec::new();
        };
        if let Some(click) = self.pending_click.take() {
            return self.handle_notification_click(click, environment_id, true);
        }
        self.start_default(environment_id)
    }

    fn choose_start(&self, environment_id: Ulid) -> startup::Start {
        startup::choose(
            &self.index,
            environment_id,
            &self.cwd,
            &self.state,
            &self.loaded.config.sidebar,
        )
    }

    fn start_default(&mut self, environment_id: Ulid) -> Vec<Effect> {
        let start = self.choose_start(environment_id);
        self.project = Some(start.project);
        let effects = match start.open {
            startup::Open::View(view) => self.show(view),
            startup::Open::NewDraft(directory) => self.await_new_thread(directory),
        };
        self.inform(start.announcement);
        effects
    }

    /// Routes an explicit [`ClickTarget`] and requests raising the terminal app. Never answers a
    /// Needs you item.
    pub fn handle_click_target(
        &mut self,
        target: ClickTarget,
        activation_token: Option<String>,
    ) -> Vec<Effect> {
        let Some(environment_id) = self.environment_id else {
            return Vec::new();
        };
        let effects =
            self.apply_click_target(Some(target), activation_token, environment_id, false);
        self.after_call(effects)
    }

    fn handle_notification_click(
        &mut self,
        click: NotificationClicked,
        environment_id: Ulid,
        is_startup: bool,
    ) -> Vec<Effect> {
        let target = ClickTarget::from_protocol(&click, environment_id);
        self.apply_click_target(target, click.activation_token, environment_id, is_startup)
    }

    fn apply_click_target(
        &mut self,
        target: Option<ClickTarget>,
        activation_token: Option<String>,
        environment_id: Ulid,
        is_startup: bool,
    ) -> Vec<Effect> {
        let context = RoutingContext {
            open_view: self.view.clone(),
            run_needs_you: self.run_needs_you_map(environment_id),
        };
        let action = route_click(target.as_ref(), &context);
        if action == ClickAction::None {
            return if is_startup {
                self.start_default(environment_id)
            } else {
                Vec::new()
            };
        }
        self.close_popup();
        let is_covered = self.is_covered();
        let mut effects = Vec::new();
        let mut opened_label: Option<String> = None;
        match action {
            ClickAction::FocusThread {
                thread_id,
                request_id,
                ..
            }
            | ClickAction::OpenThread {
                thread_id,
                request_id,
                ..
            } => {
                if let Some(thread) = self.index.thread(&thread_id) {
                    if is_startup {
                        let project_id = self.index.project_id(thread).map(str::to_owned);
                        self.project = Some(self.project_with(project_id));
                    }
                    let thread_name = thread.name().to_owned();
                    effects.extend(self.open_thread_anywhere(&thread_id));
                    if let Some(req_id) = request_id {
                        if let Some(open) = self.thread.as_mut().filter(|open| open.id == thread_id)
                        {
                            open.sought = Some(Sought::Request(req_id));
                            self.set_focus(Focus::Conversation);
                        }
                        effects.extend(self.go_to_sought());
                    } else {
                        // A Thread click always lands on the conversation Tab rather than
                        // restoring a remembered terminal Tab or Terminal Pane focus.
                        self.set_focus(self.main_region());
                    }
                    if is_covered {
                        opened_label = Some(thread_name);
                    } else if is_startup {
                        self.inform(format!("Opened {thread_name} from notification"));
                    }
                } else {
                    if is_startup {
                        effects.extend(self.start_default(environment_id));
                        self.inform("That Thread is no longer available".to_owned());
                        return effects;
                    }
                    self.inform("That Thread is no longer available".to_owned());
                }
            }
            ClickAction::FocusNeedsYou { item_id } | ClickAction::OpenNeedsYou { item_id } => {
                if is_startup {
                    self.project = Some(self.choose_start(environment_id).project);
                }
                effects.extend(self.show(View::NeedsYou));
                self.select_needs_you_item(item_id.as_deref());
                self.set_focus(Focus::Page);
                match item_id.as_deref() {
                    Some(id) if self.index.needs_you_record(id).is_none() => {
                        self.inform("That Needs you item is already resolved".to_owned());
                    }
                    None => {
                        self.inform("That Run has no Needs you entry".to_owned());
                    }
                    Some(_) if is_covered => {
                        opened_label = Some("Needs you".to_owned());
                    }
                    Some(_) => {}
                }
            }
            ClickAction::OpenThreadPicker { environment } => {
                if is_startup {
                    effects.extend(self.start_default(environment_id));
                }
                self.open_thread_picker(Some(environment));
            }
            ClickAction::None => {}
        }
        if let Some(label) = opened_label {
            self.inform(format!("Opened {label} behind the Terminal"));
        }
        effects.push(Effect::RaiseTerminal { activation_token });
        effects
    }

    fn run_needs_you_map(&self, environment_id: Ulid) -> BTreeMap<(Ulid, RunId), String> {
        self.index
            .needs_you()
            .into_iter()
            .filter_map(|(id, record)| {
                let run_id = record.run_id.clone()?;
                Some(((environment_id, run_id), id.to_owned()))
            })
            .collect()
    }

    /// Collects the currently open Views and their focus state for `view_activity` reporting.
    fn open_views(&self) -> Vec<ViewReport> {
        let Some(last_input) = self.last_input.or(self.started_at) else {
            return Vec::new();
        };
        let outer_focused = self.focus_tracker.is_focused();
        let is_covered = self.is_covered();
        let mut views = Vec::new();
        if !self.index.is_by_directory()
            && let Some(ProjectKey::One { project_id, .. }) = &self.project
        {
            views.push(ViewReport {
                object: ViewedObject::Project {
                    project_id: ProjectId::new(project_id.clone()),
                },
                focused: false,
                last_input,
            });
        }
        match self.view.as_ref() {
            Some(View::Thread { thread_id, .. }) => {
                let subagent = self.view().open_subagent().map(|it| it.id.clone());
                let thread_pane_focused = !is_covered
                    && self.tab_id().is_none()
                    && self.view().focused_pane() == Pane::Conversation;
                views.push(ViewReport {
                    object: ViewedObject::Thread {
                        thread_id: thread_id.clone(),
                    },
                    focused: outer_focused && thread_pane_focused && subagent.is_none(),
                    last_input,
                });
                if let Some(subagent_id) = subagent {
                    views.push(ViewReport {
                        object: ViewedObject::Subagent {
                            thread_id: thread_id.clone(),
                            subagent_id,
                        },
                        focused: outer_focused && thread_pane_focused,
                        last_input,
                    });
                }
            }
            Some(View::NeedsYou) => {
                views.push(ViewReport {
                    object: ViewedObject::NeedsYou,
                    focused: outer_focused && !is_covered && self.focus == Focus::Page,
                    last_input,
                });
            }
            Some(View::Settings) => {
                views.push(ViewReport {
                    object: ViewedObject::Settings,
                    focused: outer_focused && !is_covered && self.focus == Focus::Page,
                    last_input,
                });
            }
            Some(view) => {
                if let Some(page) = view.page() {
                    views.push(ViewReport {
                        object: ViewedObject::Page { page },
                        focused: outer_focused && !is_covered && self.focus == Focus::Page,
                        last_input,
                    });
                }
            }
            None => {}
        }
        let focused_terminal = self.focused_terminal();
        for terminal_id in self.terminals.shown_ids() {
            views.push(ViewReport {
                object: ViewedObject::Terminal {
                    terminal_id: terminal_id.clone(),
                },
                focused: outer_focused && focused_terminal == Some(terminal_id),
                last_input,
            });
        }
        views
    }

    fn sync_activity(&mut self) -> Vec<Effect> {
        if self.connection != ConnectionState::Connected {
            return Vec::new();
        }
        let Some(now) = self.now else {
            return Vec::new();
        };
        let views = self.open_views();
        self.activity
            .sync(&views, now)
            .into_iter()
            .map(|update| Effect::Request(update.into_request()))
            .collect()
    }

    /// Opens a View that the user asked for, or that `stead` starts on, and remembers it.
    fn show(&mut self, view: View) -> Vec<Effect> {
        let is_new = self.view.as_ref() != Some(&view);
        let mut effects = self.go_to(view.clone());
        if is_new && let Some(project) = self.project.clone() {
            effects.push(self.remember(Memory::Opened { project, view }));
        }
        effects
    }

    /// Opens a View, which gets the focus: a Thread in its composer.
    fn go_to(&mut self, view: View) -> Vec<Effect> {
        let mut effects = Vec::new();
        let is_new = self.view.as_ref() != Some(&view);
        // Asked for the open Thread, the user means its conversation.
        if let Some(thread) = &mut self.thread {
            thread.subagents.clear();
        }
        if is_new {
            effects.extend(self.leave_thread());
            self.stash_awaited_composer();
            self.page_state = PageState::default();
            let active_diff_tab =
                DiffTab::from_index(self.diff.active_tab).unwrap_or(DiffTab::Turn);
            if let View::Thread { thread_id, .. } = &view {
                if self.recent[0].as_ref() != Some(thread_id) {
                    self.recent = [Some(thread_id.clone()), self.recent[0].take()];
                }
                // Text that the user brings along was typed for this Thread just now.
                self.since_typed = match self.composer.text() {
                    "" => Duration::MAX,
                    _ => Duration::ZERO,
                };
                let written = self.closed_composer(thread_id);
                add_before(&mut self.composer, written);
                self.start_composer();
                self.thread = Some(OpenThread::new(thread_id.clone()));
                effects.push(Effect::Subscribe(Topic::ThreadLog(thread_id.clone())));
                effects.extend(self.diff_thread_switched(active_diff_tab));
            } else {
                self.diff_turn_id = None;
                self.diff_request = DiffRequestState::None;
                self.diff_awaiting_log = false;
                self.diff = DiffView::thread_panel();
                if self.panel {
                    self.diff.active_tab = active_diff_tab.index();
                }
            }
            self.view = Some(view);
            self.reset_new_thread_chip();
            self.refresh_known_chips();
            if self.thread.is_some() {
                let known = self.popover.known.clone();
                self.composer.recognize_chips(&known, false);
            }
        }
        self.left_for_new_thread = None;
        self.selection = None;
        if is_new {
            self.tab = self.remembered_tab();
        }
        self.set_focus(if is_new {
            self.last_region()
        } else {
            self.main_region()
        });
        effects
    }

    /// Closes the open Thread's View, and puts the text in its composer aside.
    fn leave_thread(&mut self) -> Option<Effect> {
        self.give_up_forking();
        self.leave_pending();
        let thread = self.thread.take()?;
        self.awaited_pane = None;
        self.resizing = false;
        self.drag = None;
        self.program_press = None;
        self.selecting = None;
        self.tab = OpenTab::default();
        self.tabs.clear();
        let composer = std::mem::take(&mut self.composer);
        self.composers.insert(thread.id, composer);
        self.popover.clear_open();
        thread.subscription.map(|id| self.unsubscribe(id))
    }

    fn remember(&mut self, memory: Memory) -> Effect {
        memory.apply(&mut self.state);
        Effect::Remember(memory)
    }

    /// Whether the group is folded, which without a choice of the user's is as it comes.
    fn is_folded(&self, group: &str, comes_folded: bool) -> bool {
        self.state.folds.get(group).copied().unwrap_or(comes_folded)
    }

    fn tty_event(&mut self, event: Event) -> Vec<Effect> {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                let is_first_alt =
                    key.modifiers.contains(KeyModifiers::ALT) && !self.state.alt_chords_seen;
                let seen = is_first_alt.then(|| self.remember(Memory::AltChordSeen));
                let mut effects = self.key(key);
                effects.splice(..0, seen);
                return effects;
            }
            Event::Paste(text) => {
                self.withdraw_quit_question();
                if self.popup.is_some() {
                    return self.paste_in_popup(&text);
                } else if self.welcome.is_some() && self.full_screen.is_none() {
                    return self.welcome_paste(&text);
                } else if self.is_typing_find() {
                    self.write_find(|query| query.push_str(one_line(&text).trim()));
                } else if self.page_state.is_searching {
                    self.write_search(|search| search.push_str(one_line(&text).trim()));
                } else if self.copying.is_some() {
                    self.paste_in_copy_mode(&text);
                } else if self.resizing {
                    // Its keys move borders, and no program gets what is typed.
                } else if self.focused_terminal().is_some() || self.terminal_popup.is_some() {
                    return self.paste_in_terminal(&text);
                } else if text.is_empty() && self.focus == Focus::Composer {
                    // A terminal sends this where the clipboard has no text, such as an image.
                    return self.ask_clipboard();
                } else if self.paste_in_question(&text) {
                } else if self.focus == Focus::Composer {
                    self.paste_in_composer(&text);
                }
            }
            Event::FocusGained => {
                self.focus_tracker.focus_gained();
                return self.note_focus_report().into_iter().collect();
            }
            Event::FocusLost => {
                self.focus_tracker.focus_lost();
                let mut effects: Vec<_> = self.note_focus_report().into_iter().collect();
                effects.extend(self.type_held_keys());
                return effects;
            }
            Event::Mouse(mouse) => {
                // A click may take the focus elsewhere.
                let is_click = matches!(mouse.kind, MouseEventKind::Down(_));
                let held = is_click.then(|| self.type_held_keys());
                let mut effects: Vec<_> = held.flatten().into_iter().collect();
                effects.extend(self.mouse(mouse));
                return effects;
            }
            Event::Resize(width, height) => self.resize_screen(Size::new(width, height)),
            _ => {}
        }
        Vec::new()
    }

    /// Remembers, the first time, that this Device's terminal reports the focus.
    fn note_focus_report(&mut self) -> Option<Effect> {
        let is_first = !self.state.focus_reports_seen;
        is_first.then(|| self.remember(Memory::FocusReportSeen))
    }

    fn resize_screen(&mut self, size: Size) {
        if self.size != size {
            self.end_quick_select();
            self.let_go_of_held();
        }
        self.size = size;
    }

    fn toggle(&mut self, toggle: Toggle) -> Vec<Effect> {
        match toggle {
            Toggle::Details => self.details = !self.details,
            Toggle::Terminal => return self.toggle_terminal_pane(),
            Toggle::Diff => {
                // An open panel may be hidden behind the conversation. Then this brings it back.
                if render::shows_panel(&self.view(), self.size) {
                    self.close_diff_panel();
                } else {
                    return self.open_diff_panel().into_iter().collect();
                }
            }
        }
        Vec::new()
    }

    /// Gives a region the focus. The conversation and the composer are in the conversation's Tab,
    /// which that opens.
    fn set_focus(&mut self, focus: Focus) {
        let tab = match focus {
            Focus::Composer | Focus::Conversation | Focus::Pending | Focus::Page => {
                OpenTab::default()
            }
            Focus::Terminal | Focus::Placeholder | Focus::Sidebar | Focus::Panel => {
                self.tab.clone()
            }
        };
        self.focus_in(focus, tab);
    }

    /// Opens a Tab, and gives a region the focus.
    fn focus_in(&mut self, focus: Focus, tab: OpenTab) {
        if self.focus != focus || self.tab != tab {
            // Find belongs to the conversation, and takes the status line while it is open.
            if self.focus == Focus::Conversation {
                self.close_find();
            }
            let is_entered = self.focus != focus && focus == Focus::Composer;
            self.focus = focus;
            self.tab = tab;
            if is_entered {
                self.start_composer();
            }
            self.awaited_pane = None;
            self.page_state.is_searching = false;
            // Under a Terminal that covers the View, copy mode, quick select and the keys pressed
            // so far are its own.
            if !self.is_covered() {
                self.copying = None;
                self.resizing = false;
                self.pending = Pending::default();
            }
        }
    }

    /// The region of the main column that a View opens in.
    fn main_region(&self) -> Focus {
        if self.view().is_thread() {
            Focus::Composer
        } else {
            Focus::Page
        }
    }

    /// Moves the focus on. In vim's INSERT the key is text, so what comes after the conversation,
    /// which Esc leads to, has to be the other regions rather than the composer. In a Terminal the
    /// key is the program's, so its Pane comes last, after every region that would be cut off.
    fn next_region(&mut self) {
        let view = self.view();
        let is_thread = view.is_thread();
        let in_conversation = is_thread && view.tab_id().is_none();
        let has_pane = match view.tab_id() {
            None => view.conversation_pane().is_some(),
            Some(_) => !view.is_on_unknown_tab(),
        };
        let has_sidebar = !self.state.sidebar_hidden || render::is_narrow(self.size);
        let regions = [
            (Focus::Composer, in_conversation),
            (Focus::Conversation, in_conversation),
            (Focus::Page, !is_thread),
            (Focus::Panel, is_thread && self.panel),
            (Focus::Sidebar, has_sidebar),
            (Focus::Terminal, has_pane),
            (Focus::Placeholder, view.is_on_unknown_tab()),
        ];
        let at = regions.iter().position(|(it, _)| *it == self.focus);
        let after = regions.iter().cycle().skip(at.unwrap_or(0) + 1);
        let mut there = after.filter(|(_, is_there)| *is_there);
        if let Some((next, _)) = there.next() {
            self.set_focus(*next);
        }
    }

    /// Hides or shows the sidebar. Where there is only room for one region, it is a sheet over
    /// the others instead, which lasts as long as it has the focus.
    fn toggle_sidebar(&mut self) -> Vec<Effect> {
        let has_focus = self.focus == Focus::Sidebar;
        if render::is_narrow(self.size) {
            self.set_focus(if has_focus {
                self.last_region()
            } else {
                Focus::Sidebar
            });
            return Vec::new();
        }
        let hidden = !self.state.sidebar_hidden || has_focus;
        if has_focus {
            self.set_focus(self.last_region());
        }
        vec![self.remember(Memory::SidebarHidden(hidden))]
    }

    /// Where the keys of the popup, the page's search or a query being typed for find, or else of
    /// the focused region, are looked up.
    fn context(&self) -> Context {
        if self.popup.is_some() || self.page_state.is_searching || self.is_typing_find() {
            return Context::Popup;
        }
        // Its other keys are its own.
        if self.copying.is_some() {
            return Context::Global;
        }
        if self.full_screen.is_some() {
            return Context::Terminal;
        }
        if self.terminal_popup.is_some() {
            return if self.is_on_ended_terminal() {
                Context::EndedTerminal
            } else {
                Context::Terminal
            };
        }
        if self.resizing {
            return Context::Resize;
        }
        match self.focus {
            Focus::Sidebar => Context::Sidebar,
            Focus::Conversation => Context::Conversation,
            Focus::Pending => Context::Pending,
            Focus::Composer => Context::Composer(match self.loaded.keymap.preset() {
                // The one that shows where nothing was written yet has no preset.
                Preset::Emacs => ComposerMode::Emacs,
                Preset::Vim => self.shown_composer().mode(),
            }),
            Focus::Terminal if self.is_on_ended_terminal() => Context::EndedTerminal,
            Focus::Terminal => Context::Terminal,
            // It has no keys of its own.
            Focus::Placeholder => Context::Global,
            Focus::Page => pages::context(self.view.as_ref()),
            Focus::Panel => Context::Diff,
        }
    }

    fn key(&mut self, key: KeyEvent) -> Vec<Effect> {
        self.notice = None;
        if self.welcome.is_some() && self.full_screen.is_none() && self.popup.is_none() {
            return self.welcome_key(key);
        }
        if self.page_state.is_searching
            && self.pending == Pending::default()
            && let (KeyCode::Char(typed), KeyModifiers::NONE | KeyModifiers::SHIFT) =
                (key.code, key.modifiers)
        {
            // Whatever `[keys.popup]` has for it.
            self.write_search(|search| search.push(typed));
            return Vec::new();
        }
        if self.popup.is_none()
            && self.is_typing_find()
            && self.pending == Pending::default()
            && let (KeyCode::Char(typed), KeyModifiers::NONE | KeyModifiers::SHIFT) =
                (key.code, key.modifiers)
        {
            self.write_find(|query| query.push(typed));
            return Vec::new();
        }
        if self.popup.is_none()
            && self.is_typing_in_copy_mode()
            && self.pending == Pending::default()
            && let (KeyCode::Char(_), KeyModifiers::NONE | KeyModifiers::SHIFT) =
                (key.code, key.modifiers)
        {
            return self.copy_mode_key(key);
        }
        if self.popup.is_none()
            && self.pending == Pending::default()
            && let Some(effects) = self.handle_popover_or_suggestion_key(key)
        {
            self.quit_asked = None;
            return effects;
        }
        if let Some(effects) = self.handle_dock_key(key) {
            self.quit_asked = None;
            return effects;
        }
        let context = self.context();
        // Where a terminal passes `Cmd+V` on, it does as `C-v` does.
        if key.code == KeyCode::Char('v')
            && key.modifiers == KeyModifiers::SUPER
            && matches!(context, Context::Composer(_))
        {
            return self.act(Action::PasteClipboard, None);
        }
        let keymap = &self.loaded.keymap;
        let resolution = keymap.resolve(&mut self.pending, context, key);
        // Only what comes next can be the second press, which may take more than one key.
        let asked = match resolution {
            Resolution::Pending => None,
            _ => self.quit_asked.take().map(|(action, _)| action),
        };
        match resolution {
            // Whatever has the focus, and whatever lies over it.
            Resolution::Action(Action::StartSteady) => self.start_steady(),
            Resolution::Action(action) if self.popup.is_some() => self.popup_action(action),
            Resolution::Action(action) if self.page_state.is_searching => {
                self.search_action(action)
            }
            Resolution::Action(action) if self.is_typing_find() => self.find_action(action),
            Resolution::Action(action) => self.act(action, asked),
            Resolution::Command(command) => {
                self.resizing = false;
                self.run_command(command)
            }
            Resolution::Pending | Resolution::Unbound => Vec::new(),
            Resolution::PassThrough { keys, option_hint } => {
                let mut effects = Vec::new();
                // Whatever a popup doesn't take is its program's, running or not.
                let is_of_popup =
                    context == Context::EndedTerminal && self.terminal_popup.is_some();
                if context == Context::Terminal || is_of_popup {
                    effects.extend(self.type_keys(&keys));
                } else {
                    for key in keys {
                        if self.popup.is_some() {
                            effects.extend(self.popup_key(key));
                        } else if self.page_state.is_searching {
                            self.search_key(key);
                        } else if self.is_typing_find() {
                            self.find_key(key);
                        } else if self.copying.is_some() {
                            effects.extend(self.copy_mode_key(key));
                        } else if !self.resizing {
                            self.plain_key(key);
                        }
                    }
                }
                let hint = option_hint.and_then(|hint| self.hint_at_option(&hint));
                effects.extend(hint);
                effects
            }
        }
    }

    /// Says once, on this Device, how to get an Alt chord that arrived as a character.
    fn hint_at_option(&mut self, hint: &OptionHint) -> Option<Effect> {
        if self.state.hints_shown.contains(OPTION_HINT) {
            return None;
        }
        let OptionHint {
            typed,
            chord,
            prefix_form,
        } = hint;
        let instead = prefix_form.as_ref();
        let instead = instead.map(|keys| format!("Press {keys} instead, or set"));
        let instead = instead.unwrap_or_else(|| "Set".to_owned());
        self.tip = Some(Tip {
            title: "Tip",
            text: format!(
                "Your terminal typed `{typed}` for Option, so {chord} didn't arrive. {instead} \
                 your terminal to send Option as Alt (Meta): \"Use Option as Meta Key\" in \
                 Terminal.app, \"Esc+\" in iTerm2, `macos-option-as-alt` in Ghostty."
            ),
            time_left: TIP_TIME,
        });
        Some(self.remember(Memory::HintShown(OPTION_HINT.to_owned())))
    }

    /// Carries out an action, where `asked` is the key that asked to be pressed again just
    /// before.
    fn act(&mut self, action: Action, asked: Option<Action>) -> Vec<Effect> {
        if self.full_screen.is_some() {
            return self.full_screen_action(action);
        }
        if self.terminal_popup.is_some() {
            return self.terminal_popup_action(action);
        }
        // What isn't about resizing ends resize mode, and is carried out. The keys can be looked
        // up meanwhile.
        let resize = resize_of(action);
        if resize.is_none() && !matches!(action, Action::ResizeMode | Action::Help) {
            self.resizing = false;
        }
        if let Some((towards, cells)) = resize {
            return self.resize_pane(towards, cells).into_iter().collect();
        }
        // As any other key would, an action cancels `d` and `c`. For Esc that is all.
        let is_operating = self.focus == Focus::Composer && self.composer_mut().cancel_operator();
        match action {
            Action::FocusConversation if is_operating => {}
            Action::ToggleSidebar => return self.toggle_sidebar(),
            Action::ThreadOptions => {
                return self.open_thread_options(ThreadOptionField::Profile);
            }
            Action::CycleMode => return self.cycle_mode(),
            Action::NextRegion => self.next_region(),
            Action::NormalMode if self.focus == Focus::Composer => {
                self.composer_mut().enter_normal();
            }
            Action::NormalMode => {}
            Action::FocusConversation => self.set_focus(Focus::Conversation),
            Action::FocusComposer if self.view().is_thread() => self.set_focus(Focus::Composer),
            Action::FocusComposer => {}
            Action::NextThread => return self.step_thread(false),
            Action::PreviousThread => return self.step_thread(true),
            Action::NextNeedsYou => return self.step_needs_you(false),
            Action::PreviousNeedsYou => return self.step_needs_you(true),
            Action::OpenThread(number) => return self.open_thread_number(number),
            Action::LastThread => return self.open_last_thread(),
            Action::PickThread => self.open_picker(PickerKind::Threads),
            Action::NextProject => return self.step_project(false),
            Action::PreviousProject => return self.step_project(true),
            Action::PickProject => self.open_picker(PickerKind::Projects),
            Action::PickFile => return self.open_file_picker(),
            Action::Help => self.toggle_help(),
            Action::NewThread => return self.new_thread(),
            Action::Quit => return vec![Effect::Exit(Exit::Quit)],
            Action::QuitIfEmpty => return self.quit_if_empty(asked),
            Action::Cancel => return self.cancel(asked),
            Action::StopTurn => return self.stop_turn_or_work().into_iter().collect(),
            Action::Send => return self.send(Way::Usual),
            Action::SendOtherWay => return self.send_other_way(),
            Action::EditPending => return self.edit_older_pending(),
            Action::EditNewerPending => return self.edit_newer_pending(),
            Action::SelectPending => self.select_newest_pending(),
            Action::EditMessage
            | Action::CancelMessage
            | Action::MoveMessageDown
            | Action::MoveMessageUp
            | Action::SendMessageNow => return self.act_on_pending(action),
            Action::Approve => return self.answer_approval(ApprovalChoice::Approve),
            Action::AlwaysAllow => return self.answer_approval(ApprovalChoice::AlwaysAllow),
            Action::Deny => return self.answer_approval(ApprovalChoice::Deny),
            Action::PreviousQuestion => {
                if !self.is_answering_question()
                    && self.focus == Focus::Conversation
                    && self.view().shows_new_thread_chips()
                {
                    self.step_new_thread_chip(true);
                } else {
                    self.question_back();
                }
            }
            Action::SkipQuestion => {
                if !self.is_answering_question()
                    && self.popover.shown.is_none()
                    && self.active_suggestion().is_none()
                    && self.view().shows_new_thread_chips()
                {
                    self.step_new_thread_chip(false);
                } else {
                    return self.skip_question();
                }
            }
            Action::DismissQuestion => return self.dismiss_question(),
            Action::Newline => {
                if self.is_question_composer_locked() {
                    return Vec::new();
                }
                let known = self.popover.known.clone();
                let chip = self.composer_mut().chipify_before_cursor(&known);
                self.attach_typed(chip);
                self.composer_mut().newline();
                self.after_question_composer_edit();
            }
            Action::PasteClipboard => return self.ask_clipboard(),
            Action::OpenChip => return self.open_chip(),
            Action::ImplementPlan => return self.implement_plan(),
            Action::SelectNext
            | Action::SelectPrevious
            | Action::SelectFirst
            | Action::SelectLast => self.move_to(action),
            Action::Open if self.focus == Focus::Sidebar => return self.open_selected(),
            Action::Fold if self.focus == Focus::Sidebar => return self.fold_selected(),
            Action::Open if self.focus == Focus::Conversation => {
                if self.is_answering_question() && self.cursor_confirms_question() {
                    return self.confirm_question();
                }
                if self.view().shows_new_thread_chips() {
                    return self.activate_new_thread_chip(self.view().new_thread_chip());
                }
                return self.open_or_fold_block().into_iter().collect();
            }
            Action::Fold if self.focus == Focus::Conversation => self.fold_around_cursor(),
            Action::Open | Action::Fold if self.focus == Focus::Panel => self.toggle_diff_fold(),
            Action::Close if self.focus == Focus::Panel => self.close_diff_panel(),
            Action::Close => self.page_state.sheet = None,
            // Behind a sheet, nothing folds.
            Action::Fold if self.shows_sheet() => {}
            Action::Open => return self.on_page(outline::Outline::open),
            Action::Fold => return self.on_page(outline::Outline::fold),
            Action::NextPageTab if self.focus == Focus::Panel => {
                return self.step_diff_tab(1).into_iter().collect();
            }
            Action::PreviousPageTab if self.focus == Focus::Panel => {
                return self.step_diff_tab(-1).into_iter().collect();
            }
            Action::NextPageTab => return self.turn_page(1),
            Action::PreviousPageTab => return self.turn_page(-1),
            Action::OpenDiffInPager => {
                return self.open_current_diff_in_pager();
            }
            Action::SearchPage => self.start_search(),
            Action::FilterPage => self.open_filters(),
            Action::OpenLink => return self.open_link().into_iter().collect(),
            Action::ToggleUsageShow => return self.toggle_usage_show().into_iter().collect(),
            Action::ToggleUsageUnit => self.toggle_usage_unit(),
            Action::ToggleUsageBreakdown => self.toggle_usage_breakdown(),
            Action::EditInEditor => return self.edit_selected_file(),
            Action::Find if self.focus == Focus::Conversation => self.start_find(),
            Action::FindNext => return self.step_find(true).into_iter().collect(),
            Action::FindPrevious => return self.step_find(false).into_iter().collect(),
            Action::OpenAll => self.open_or_fold_turns(),
            Action::Peek => self.peek(),
            Action::MoreOutputLines => return self.step_output_lines(true).into_iter().collect(),
            Action::FewerOutputLines => return self.step_output_lines(false).into_iter().collect(),
            Action::LeaveSubagent => {
                if self.subagent_views() == 0
                    && self.focus == Focus::Conversation
                    && self.view().shows_new_thread_chips()
                {
                    self.step_new_thread_chip(true);
                } else {
                    self.leave_subagent();
                }
            }
            Action::StopSubagent | Action::BackgroundSubagent | Action::SteerSubagent => {
                return self.control_subagent(action).into_iter().collect();
            }
            Action::ConversationSettings => self.open_conversation_settings(),
            Action::OverrideSetting => self.override_setting(),
            Action::ClearSetting => return self.clear_setting(),
            Action::AddProfile => self.add_profile(),
            Action::RenameProfile => self.rename_profile(),
            Action::SignIn => return self.sign_in(),
            Action::ShowRunningWork => self.open_running_work(),
            Action::ToggleTerminalPane => return self.toggle_terminal_pane(),
            Action::SplitBeside => return self.split(SplitDirection::Beside),
            Action::SplitBelow => return self.split(SplitDirection::Below),
            Action::NewTab => return self.new_tab().into_iter().collect(),
            Action::NextTab => self.step_tab(false),
            Action::PreviousTab => self.step_tab(true),
            Action::MoveTabLeft => {
                return self.move_tab(MoveDirection::Left).into_iter().collect();
            }
            Action::MoveTabRight => {
                return self.move_tab(MoveDirection::Right).into_iter().collect();
            }
            Action::FocusPaneLeft => self.move_focus(Direction::Left),
            Action::FocusPaneDown => self.move_focus(Direction::Down),
            Action::FocusPaneUp => self.move_focus(Direction::Up),
            Action::FocusPaneRight => self.move_focus(Direction::Right),
            Action::ZoomPane => return self.toggle_zoom().into_iter().collect(),
            Action::ClosePane => return self.close_pane(),
            Action::RenameTab | Action::CloseTab if self.view().is_on_unknown_tab() => {
                self.inform(NEEDS_NEWER.to_owned());
            }
            Action::RenameTab => self.ask_tab_name(),
            Action::CloseTab => return self.close_tab(),
            Action::ShowTab(number) => self.show_tab(number),
            Action::NextPane => self.next_pane(),
            Action::LastPane => self.last_pane(),
            Action::SwapPaneLeft => {
                return self.swap_pane(Direction::Left).into_iter().collect();
            }
            Action::SwapPaneDown => {
                return self.swap_pane(Direction::Down).into_iter().collect();
            }
            Action::SwapPaneUp => return self.swap_pane(Direction::Up).into_iter().collect(),
            Action::SwapPaneRight => {
                return self.swap_pane(Direction::Right).into_iter().collect();
            }
            Action::MovePaneToNewTab => return self.move_pane_to_new_tab(),
            Action::ResizeMode => self.start_resize_mode(),
            // That it isn't a resize has ended the mode already.
            Action::LeaveResizeMode => {}
            Action::LeaveTerminal => self.set_focus(self.main_region()),
            Action::RestartTerminal => {
                let restart = |terminal_id| RequestBody::TerminalRestart { terminal_id };
                return self.ask_of_terminal(restart).into_iter().collect();
            }
            Action::CloseTerminal => {
                let close = |terminal_id| RequestBody::TerminalClose { terminal_id };
                return self.ask_of_terminal(close).into_iter().collect();
            }
            Action::CopyMode => self.start_copy_mode(),
            Action::QuickSelect => self.start_quick_select(),
            Action::EditScrollback => return self.edit_scrollback().into_iter().collect(),
            Action::CopyItem => return self.copy_item().into_iter().collect(),
            Action::CopyThreadId => return self.copy_target_thread_id().into_iter().collect(),
            Action::PinThread => return self.pin_or_unpin_thread(),
            Action::RenameThread => return self.ask_thread_rename_selected(),
            Action::RegenerateThreadTitle => return self.regenerate_thread_title(),
            Action::ArchiveThread => return self.archive_or_unarchive_selected(),
            Action::ArchiveOrDeleteThread => return self.open_close_thread_dialog(),
            Action::ForkThread => return self.fork_at_cursor(),
            Action::RewindThread => self.ask_rewind(),
            Action::EditFromHere => self.edit_from_here(),
            action => self.not_yet(&action.description()),
        }
        Vec::new()
    }

    /// Says that something the shell has a place for doesn't exist yet.
    fn not_yet(&mut self, what: &str) {
        self.inform(format!("{what}: not built yet"));
    }

    /// A key that isn't bound.
    fn plain_key(&mut self, key: KeyEvent) {
        // A program that has ended has no use for it, nor has what stands in for a Tab.
        if matches!(self.focus, Focus::Terminal | Focus::Placeholder) {
            return;
        }
        let page = self.page_height();
        match key.code {
            KeyCode::PageUp if self.shows_sheet() => return self.scroll_sheet(-SHEET_PAGE),
            KeyCode::PageDown if self.shows_sheet() => return self.scroll_sheet(SHEET_PAGE),
            KeyCode::PageUp if self.focus == Focus::Panel => return self.scroll_diff_page(true),
            KeyCode::PageDown if self.focus == Focus::Panel => return self.scroll_diff_page(false),
            KeyCode::Char('J')
                if self.focus == Focus::Panel
                    && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) =>
            {
                return self.scroll_diff(1);
            }
            KeyCode::Char('K')
                if self.focus == Focus::Panel
                    && matches!(key.modifiers, KeyModifiers::NONE | KeyModifiers::SHIFT) =>
            {
                return self.scroll_diff(-1);
            }
            // In another Tab, the conversation doesn't show.
            KeyCode::PageUp | KeyCode::PageDown if self.tab_id().is_some() => return,
            KeyCode::PageUp => return self.scroll_up(page),
            KeyCode::PageDown => return self.scroll_down(page),
            KeyCode::Esc if self.focus == Focus::Conversation => return self.close_find(),
            KeyCode::Right | KeyCode::Char('l')
                if self.focus == Focus::Conversation && self.view().shows_new_thread_chips() =>
            {
                return self.step_new_thread_chip(false);
            }
            _ => {}
        }
        if self.focus == Focus::Composer {
            self.write_key(key);
        }
    }

    /// Moves through the sidebar's entries, the page's or the conversation's blocks.
    fn move_to(&mut self, action: Action) {
        match (self.focus, action) {
            (Focus::Page, _) if self.shows_sheet() => self.scroll_sheet(match action {
                Action::SelectNext => 1,
                Action::SelectPrevious => -1,
                Action::SelectFirst => isize::MIN,
                _ => isize::MAX,
            }),
            (Focus::Page, _) => self.move_on_page(match action {
                Action::SelectNext => Move::Next,
                Action::SelectPrevious => Move::Previous,
                Action::SelectFirst => Move::First,
                _ => Move::Last,
            }),
            (Focus::Sidebar, _) => {
                let view = self.view();
                let sidebar = view.sidebar();
                let entries = sidebar.entries(|id| view.view_of(id));
                let selected = view.selected(&sidebar);
                let at = entries.iter().position(|it| Some(it) == selected.as_ref());
                let last = entries.len().saturating_sub(1);
                let to = match (action, at) {
                    (Action::SelectNext, Some(at)) => (at + 1).min(last),
                    (Action::SelectPrevious, Some(at)) => at.saturating_sub(1),
                    (Action::SelectLast, _) => last,
                    _ => 0,
                };
                self.selection = entries.get(to).cloned();
            }
            (Focus::Conversation, Action::SelectNext) if self.view().shows_new_thread_chips() => {
                self.step_new_thread_chip(false);
            }
            (Focus::Conversation, Action::SelectPrevious)
                if self.view().shows_new_thread_chips() =>
            {
                self.step_new_thread_chip(true);
            }
            (Focus::Conversation, Action::SelectNext) => self.next_block(),
            (Focus::Conversation, Action::SelectPrevious) => self.previous_block(),
            (Focus::Conversation, Action::SelectFirst) => self.first_block(),
            (Focus::Conversation, Action::SelectLast) => self.last_block(),
            (Focus::Panel, action) => self.move_in_diff(action),
            (Focus::Pending, action) => self.step_pending(action),
            _ => {}
        }
    }

    fn selected(&self) -> Option<Entry> {
        let view = self.view();
        view.selected(&view.sidebar())
    }

    fn open_selected(&mut self) -> Vec<Effect> {
        match self.selected() {
            Some(entry) => self.open_entry(entry),
            None => Vec::new(),
        }
    }

    /// Opens an entry of the sidebar, which for the Archived group folds or unfolds it.
    fn open_entry(&mut self, entry: Entry) -> Vec<Effect> {
        match entry {
            Entry::View(view) => match view.page() {
                Some(page) => self.open_page(PageRoute::page(page)),
                None => self.show(view),
            },
            Entry::NewThread => self.new_thread(),
            Entry::Palette => {
                self.open_picker(PickerKind::Commands);
                Vec::new()
            }
            Entry::Archived => self.fold_archived(),
        }
    }

    /// Folds or unfolds the group that the selection is in.
    fn fold_selected(&mut self) -> Vec<Effect> {
        let in_archived = match self.selected() {
            Some(Entry::Archived) => true,
            Some(Entry::View(View::Thread { thread_id, .. })) => {
                let thread = self.index.thread(&thread_id);
                thread.is_some_and(|thread| thread.archived)
            }
            _ => false,
        };
        if in_archived {
            self.fold_archived()
        } else {
            Vec::new()
        }
    }

    fn fold_archived(&mut self) -> Vec<Effect> {
        self.selection = Some(Entry::Archived);
        vec![self.remember(Memory::Folded {
            group: sidebar::ARCHIVED.to_owned(),
            folded: !self.is_folded(sidebar::ARCHIVED, true),
        })]
    }

    /// Asks for a new Thread in `directory`, and leaves the open View for it. What is typed from
    /// here on is for that Thread.
    fn await_new_thread(&mut self, directory: String) -> Vec<Effect> {
        self.await_new_thread_with(directory, None, None)
    }

    /// Stashes the draft text or attachments typed for an in-flight `ThreadCreate` before leaving
    /// it for another View or new Draft.
    fn stash_awaited_composer(&mut self) {
        if let Some(id) = self.awaited.take() {
            let composer = std::mem::take(&mut self.composer);
            if !composer.text().is_empty() || !composer.attachments().is_empty() {
                self.new_composers.insert(id, composer);
            }
        }
    }

    /// Asks for a new Thread in `directory` with optional `options` and `workspace` strategy,
    /// leaving the open View for it so anything typed from here on goes to the new Thread.
    pub(super) fn await_new_thread_with(
        &mut self,
        directory: String,
        options: Option<Box<ThreadOptions>>,
        workspace: Option<Box<WorkspaceStrategy>>,
    ) -> Vec<Effect> {
        let left = self.leave_thread();
        self.stash_awaited_composer();
        add_before(&mut self.composer, std::mem::take(&mut self.kept));
        self.left_for_new_thread = self.view.take();
        self.selection = None;
        self.set_focus(Focus::Composer);
        self.start_composer();
        let create = Effect::Request(RequestBody::ThreadCreate {
            cwd: directory,
            title: None,
            options,
            workspace,
        });
        left.into_iter().chain([create]).collect()
    }

    /// Queues the message where it would steer the Turn, and the other way around. With nothing
    /// written, that sends the oldest queued message now.
    fn send_other_way(&mut self) -> Vec<Effect> {
        if self.is_question_submitting() {
            return Vec::new();
        }
        if self.thread.is_none() || self.subagent_views() > 0 || self.is_editing_pending() {
            return self.send_thread_message(Way::Usual);
        }
        if self.shown_composer().text().trim().is_empty()
            && self.shown_composer().attachments().is_empty()
        {
            return self.send_oldest_queued();
        }
        self.send_thread_message(self.other_way())
    }

    /// Sends the message this way, unless it is blank or there is no Thread to send it to yet. The
    /// edit of a Pending message is saved instead, and a docked question confirms/submits its
    /// answer.
    fn send(&mut self, way: Way) -> Vec<Effect> {
        if self.is_editing_pending() {
            return self.save_edit();
        }
        if self.is_answering_question() {
            return self.confirm_question();
        }
        self.send_thread_message(way)
    }

    fn send_thread_message(&mut self, way: Way) -> Vec<Effect> {
        if self.is_editing_pending() {
            return self.save_edit();
        }
        if self.thread.is_none() || self.shown_composer().text().trim().is_empty() {
            if !self.shown_composer().attachments().is_empty() {
                self.inform("Write a message to send the attachments with".to_owned());
            }
            return Vec::new();
        }
        if self.waits_for_upload() {
            return Vec::new();
        }
        // Their chips go with the text.
        let attachments = self.shown_composer().attachments();
        let text = self.composer_mut().take();
        self.start_composer();
        self.popover.clear_open();
        if self.view().open_subagent().is_some() {
            return self.send_to_subagent(text).into_iter().collect();
        }
        if let Some(effects) = self.send_stead_command(&text) {
            return effects;
        }
        let text = self.rewrite_skills(&text);
        if let Some(thread) = &mut self.thread {
            thread.note_sent(&text);
        }
        // And so do those without chips.
        self.composer_mut().take_attachments();
        match way {
            Way::Queue => self.send_message(text, attachments, Some(FollowUp::Queue)),
            Way::Interrupt => self.send_in_view(attachments, |thread_id, attachments| {
                RequestBody::ThreadInterruptAndSend {
                    thread_id,
                    text,
                    attachments,
                }
            }),
            Way::Opposite => {
                let effect = self.send_opposite(text, attachments);
                effect.into_iter().collect()
            }
            Way::Usual => self.send_message(text, attachments, None),
        }
    }

    /// Sends the open Thread a message with these files, and goes to the end of the conversation.
    fn send_message(
        &mut self,
        text: String,
        attachments: Vec<StoredAttachment>,
        follow_up: Option<FollowUp>,
    ) -> Vec<Effect> {
        self.send_in_view(attachments, |thread_id, attachments| {
            RequestBody::ThreadSend {
                thread_id,
                text,
                follow_up,
                attachments,
            }
        })
    }

    /// Sends the open Thread the message that `body` makes with these files, and goes to the end of
    /// the conversation.
    fn send_in_view(
        &mut self,
        attachments: Vec<StoredAttachment>,
        body: impl FnOnce(ThreadId, Vec<ContentRef>) -> RequestBody,
    ) -> Vec<Effect> {
        let Some(thread) = &mut self.thread else {
            return Vec::new();
        };
        thread.main.scroll = 0;
        let body = body(thread.id.clone(), drafts::refs(&attachments));
        self.lifecycle.sending(&body, attachments);
        vec![Effect::Request(body)]
    }

    /// Has the agent carry out the plan it proposed, turning plan mode off first when the live
    /// capabilities include it. What is in the composer stays there.
    fn implement_plan(&mut self) -> Vec<Effect> {
        if self.view().proposed_plan().is_none() {
            self.inform("There is no plan to implement".to_owned());
            return Vec::new();
        }
        let mut effects = Vec::new();
        if let Some((thread_id, record)) = self.view().open_thread_record()
            && record.plan_mode
            && supports_capability(record, CAP_PLAN_MODE)
        {
            effects.push(Effect::Request(RequestBody::ThreadSetOptions {
                thread_id: thread_id.clone(),
                options: ThreadOptions {
                    plan_mode: Some(false),
                    ..ThreadOptions::default()
                },
                on_background_work: None,
            }));
        }
        effects.extend(self.send_message(IMPLEMENT.to_owned(), Vec::new(), None));
        effects
    }

    /// The request that interrupts the open Thread's Turn, if one is running or due.
    fn interrupt(&self) -> Option<Effect> {
        let thread = self.thread.as_ref()?;
        (self.status() == ThreadStatus::Working).then(|| {
            Effect::Request(RequestBody::ThreadInterrupt {
                thread_id: thread.id.clone(),
            })
        })
    }

    fn status(&self) -> ThreadStatus {
        let Some(thread) = self.thread.as_ref().filter(|thread| thread.loaded) else {
            return ThreadStatus::Opening;
        };
        let is_interrupt = |body: &RequestBody| matches!(body, RequestBody::ThreadInterrupt { thread_id } if *thread_id == thread.id);
        if self.unanswered.values().any(is_interrupt) {
            ThreadStatus::Interrupting
        } else if self.sending() > 0 || thread.is_working() {
            ThreadStatus::Working
        } else {
            ThreadStatus::Idle
        }
    }

    /// How many messages to the open Thread Steady hasn't answered yet.
    fn sending(&self) -> usize {
        let Some(thread) = &self.thread else {
            return 0;
        };
        let is_send = |body: &&RequestBody| {
            matches!(
                body,
                RequestBody::ThreadSend { thread_id, .. }
                | RequestBody::ThreadInterruptAndSend { thread_id, .. }
                    if *thread_id == thread.id
            )
        };
        let undecided = self.pending_messages.undecided(&thread.id);
        self.unanswered.values().filter(is_send).count() + undecided
    }
}

/// Outcome of checking an incoming event against a subscription id's pending stale endings.
enum StaleEvent<'a> {
    NotStale,
    Dropped,
    RetiredRefusal(RetiredSubscription, &'a RequestError),
}

/// An ended subscription whose trailing events have not all been drained from `Client::events()`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PendingEnd {
    /// An [`Effect::Unsubscribe`] was emitted; wait for `Unsubscribed` or `UnsubscribeFailed`.
    Unsubscribe,
    /// A live subscription was displaced when [`App::subscribed`] saw its id reused; wait for
    /// the queued `SubscribeFailed` that freed the id on the worker thread.
    SubscribeFailed(RetiredSubscription),
}

/// The owner whose subscription id was reused after a queued `SubscribeFailed`.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RetiredSubscription {
    Index,
    Thread(ThreadId, u64),
    Terminal(TerminalId, u64),
}

/// Places `Effect::TerminalInput`, `Effect::Unsubscribe`, and `Effect::ResizeTerminal` from
/// `synced` before any `Effect::Subscribe` already in `effects` (without crossing an `Exit` or
/// `Configure`), preserving `tell_focus -> unsubscribe -> resize` order so focus-out reaches a
/// detaching terminal before its unsubscribe, stale unsubscribes mark freed ids closing, and
/// existing-subscription input or resizes run before new subscriptions allocate ids.
fn merge_terminal_effects(effects: &mut Vec<Effect>, synced: Vec<Effect>) {
    let boundary = effects
        .iter()
        .position(|effect| matches!(effect, Effect::Exit(_) | Effect::Configure { .. }))
        .unwrap_or(effects.len());
    let Some(insert_at) = effects[..boundary]
        .iter()
        .position(|effect| matches!(effect, Effect::Subscribe(_)))
    else {
        effects.extend(synced);
        return;
    };
    let (before_subscribe, rest): (Vec<_>, Vec<_>) = synced.into_iter().partition(|effect| {
        matches!(
            effect,
            Effect::TerminalInput(..) | Effect::Unsubscribe(_) | Effect::ResizeTerminal(..)
        )
    });
    effects.splice(insert_at..insert_at, before_subscribe);
    effects.extend(rest);
}

/// The subscription id carried by `event`, if it belongs to a subscription.
fn subscription_of(event: &ClientEvent) -> Option<SubscriptionId> {
    match event {
        ClientEvent::Subscribed { subscription_id }
        | ClientEvent::SubscribeFailed {
            subscription_id, ..
        }
        | ClientEvent::Unsubscribed { subscription_id }
        | ClientEvent::UnsubscribeFailed {
            subscription_id, ..
        }
        | ClientEvent::ThreadLogSnapshot {
            subscription_id, ..
        }
        | ClientEvent::ThreadLogPage {
            subscription_id, ..
        }
        | ClientEvent::ThreadLogPageFailed {
            subscription_id, ..
        }
        | ClientEvent::ThreadLogEntry {
            subscription_id, ..
        }
        | ClientEvent::EnvironmentIndexSnapshot {
            subscription_id, ..
        }
        | ClientEvent::EnvironmentIndexChange {
            subscription_id, ..
        }
        | ClientEvent::TerminalAttached {
            subscription_id, ..
        }
        | ClientEvent::TerminalResync {
            subscription_id, ..
        }
        | ClientEvent::TerminalOutput {
            subscription_id, ..
        } => Some(*subscription_id),
        _ => None,
    }
}

/// Whether the user means something new by the event, rather than lets go of a key or a button, or
/// moves the mouse.
fn is_deliberate(event: &Event) -> bool {
    match event {
        Event::Key(key) => key.kind != KeyEventKind::Release,
        Event::Mouse(mouse) => !matches!(
            mouse.kind,
            MouseEventKind::Moved | MouseEventKind::Drag(_) | MouseEventKind::Up(_)
        ),
        Event::Paste(_) => true,
        _ => false,
    }
}

/// Whether what Steady makes of this request is nothing to tell the user.
fn is_quiet(body: &RequestBody) -> bool {
    matches!(
        body,
        RequestBody::ViewActivity { .. }
            | RequestBody::ViewClose { .. }
            | RequestBody::ThreadMarkRead { .. }
            | RequestBody::ThreadSetDraft { .. }
            | RequestBody::TerminalPalette { .. }
            // It says itself whether there is anything new.
            | RequestBody::SettingsText
    )
}

/// Puts the text of `earlier` before what `composer` has.
fn add_before(composer: &mut Composer, earlier: Composer) {
    composer.restore_from(earlier);
}
