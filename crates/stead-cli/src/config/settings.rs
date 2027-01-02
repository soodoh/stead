//! `config.toml`'s typed form. The doc comments are also its JSON Schema's descriptions, which
//! the Settings View and editors show.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::look::{self, Chips, HarnessLook, ModeIndicator, Statusline};
use crate::keymap::KeysConfig;

/// Stead's settings on this Device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
#[schemars(title = "Stead's config.toml")]
pub struct Config {
    /// Ask before something is closed, archived or stopped. Delete always asks.
    pub confirm_destructive: bool,
    /// What the conversation shows.
    pub conversation: Conversation,
    /// The diff View.
    pub diff: Diff,
    /// The sidebar.
    pub sidebar: Sidebar,
    /// Usage figures.
    pub usage: Usage,
    /// The New thread picker that All Projects opens.
    pub new_thread: NewThread,
    /// Terminals.
    pub terminal: Terminal,
    /// What the bottom bar calls the Tabs.
    pub tabs: Tabs,
    /// How each Harness looks, by its name.
    #[serde(deserialize_with = "look::harnesses")]
    pub harness: BTreeMap<String, HarnessLook>,
    /// The lines under the composer.
    pub statusline: Statusline,
    /// Shows the composer's mode, and the Thread's when it isn't supervised.
    pub mode_indicator: ModeIndicator,
    /// How commands, skills, files and images look in a message.
    pub chips: Chips,
    /// What each key does.
    pub keys: KeysConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            confirm_destructive: true,
            conversation: Conversation::default(),
            diff: Diff::default(),
            sidebar: Sidebar::default(),
            usage: Usage::default(),
            new_thread: NewThread::default(),
            terminal: Terminal::default(),
            tabs: Tabs::default(),
            harness: look::default_harnesses(),
            statusline: Statusline::default(),
            mode_indicator: ModeIndicator::default(),
            chips: Chips::default(),
            keys: KeysConfig::default(),
        }
    }
}

/// `[conversation]`: one setting per kind of thing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Conversation {
    /// The agent's thoughts.
    pub thinking: Thinking,
    /// Tool calls.
    pub tools: ToolCalls,
    /// A running command's output.
    pub output: CommandOutput,
    /// How many lines of output show, or fewer where the conversation is low.
    pub output_lines: u16,
    /// Subagents.
    pub subagents: Subagents,
    /// What the agent writes between steps.
    pub messages: Messages,
    /// Finished Turns.
    pub finished: FinishedTurns,
    /// How much moves.
    pub motion: Motion,
}

impl Default for Conversation {
    fn default() -> Self {
        Self {
            thinking: Thinking::default(),
            tools: ToolCalls::default(),
            output: CommandOutput::default(),
            output_lines: 5,
            subagents: Subagents::default(),
            messages: Messages::default(),
            finished: FinishedTurns::default(),
            motion: Motion::default(),
        }
    }
}

/// Declares the values that a setting can have. The first is the default.
macro_rules! choices {
    ($($(#[$doc:meta])* $name:ident {
        $(#[$first_doc:meta])* $first:ident,
        $($(#[$value_doc:meta])* $value:ident,)+
    })+) => {$(
        $(#[$doc])*
        #[derive(
            Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema,
        )]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $(#[$first_doc])*
            #[default]
            $first,
            $($(#[$value_doc])* $value,)+
        }
    )+};
}
pub(super) use choices;

choices! {
    /// What shows of the agent's thoughts.
    Thinking {
        /// A few lines while it thinks, then one line.
        Collapse,
        /// All of them.
        Show,
        /// Nothing.
        Hide,
    }

    /// What shows of tool calls.
    ToolCalls {
        /// One line for a run of calls.
        Group,
        /// One line for each call.
        List,
        /// Only the calls that are running or have failed.
        Failed,
        /// Nothing.
        Hide,
    }

    /// Where a running command's output shows.
    CommandOutput {
        /// Under the command.
        Inline,
        /// In a box above the composer.
        Panel,
        /// Nowhere.
        Hide,
    }

    /// How Subagents show.
    Subagents {
        /// One line each.
        Rows,
        /// A box while it runs, then one line.
        Cards,
        /// Only in the running-work line.
        Hide,
    }

    /// Whether what the agent writes between steps shows.
    Messages {
        /// All of it.
        Show,
        /// Only its last reply.
        Hide,
    }

    /// What becomes of a Turn once it has finished.
    FinishedTurns {
        /// Everything but the last reply folds to one line.
        Fold,
        /// Messages stay, and tool calls fold to one line.
        KeepMessages,
        /// Nothing folds.
        Open,
    }

    /// How much moves.
    Motion {
        /// Everything.
        Full,
        /// Text and a slow spinner, without shimmer.
        Reduced,
        /// Only the timer.
        Off,
    }

    /// How a diff is laid out.
    DiffLayout {
        /// Old and new lines in one column.
        Unified,
        /// Old and new side by side.
        Split,
    }

    /// Which usage figure shows.
    UsageFigure {
        /// How much is left.
        Left,
        /// How much is used.
        Used,
    }

    /// What happens when a program in a Terminal copies with OSC 52.
    Osc52 {
        /// The text goes to your clipboard.
        Write,
        /// Nothing.
        Off,
    }

    /// Where the conversation's terminal Pane shows.
    TerminalPanel {
        /// Below the conversation, which keeps 60% of the height.
        Bottom,
        /// At the right of the conversation, which keeps 55% of the width.
        Right,
        /// Over the conversation.
        Full,
    }

    /// Where moving left or right goes from a Pane at the edge of its Tab.
    TerminalEdge {
        /// To the previous or next Tab.
        Tab,
        /// To the other side of the same Tab.
        Wrap,
    }
}

/// `[diff]`: the diff View.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Diff {
    /// How it is laid out.
    pub layout: DiffLayout,
    /// Leave out changes that are only white space.
    pub ignore_whitespace: bool,
    /// The files that start folded, as glob patterns.
    pub collapse: Vec<String>,
}

impl Default for Diff {
    fn default() -> Self {
        Self {
            layout: DiffLayout::default(),
            ignore_whitespace: false,
            collapse: vec!["*.lock".to_owned()],
        }
    }
}

/// `[sidebar]`: what the sidebar lists.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Sidebar {
    /// The groups of Threads it has, from the top.
    pub groups: Vec<SidebarGroup>,
    /// Hide the Threads that have one of these tags.
    pub hide_tagged: Vec<String>,
    /// Show the New thread entry.
    pub show_new_thread: bool,
    /// Show the Command Palette entry.
    pub show_palette: bool,
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            groups: vec![
                SidebarGroup::Drafts,
                SidebarGroup::Active,
                SidebarGroup::Archived,
            ],
            hide_tagged: Vec::new(),
            show_new_thread: true,
            show_palette: true,
        }
    }
}

/// A group of Threads in the sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SidebarGroup {
    /// New Threads with no message yet.
    Drafts,
    /// Active Threads, with the pinned ones first.
    Active,
    /// Archived Threads.
    Archived,
}

/// `[usage]`: usage figures.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Usage {
    /// Which figure shows, in the statusline and on the Usage page.
    pub show: UsageFigure,
}

/// `[new_thread]`: the New thread picker.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct NewThread {
    /// Offer the git repositories that zoxide knows and that aren't Projects yet.
    pub zoxide: bool,
}

impl Default for NewThread {
    fn default() -> Self {
        Self { zoxide: true }
    }
}

/// `[terminal]`: Terminals.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Terminal {
    /// Where the conversation's terminal Pane shows. In a window under 80 columns wide it is always
    /// over the conversation.
    pub panel: TerminalPanel,
    /// Where moving left or right goes from a Pane at the edge of its Tab.
    pub edge: TerminalEdge,
    /// Whether a program can write to your clipboard with OSC 52. It can never read it, and what
    /// you copy in Stead itself always gets there.
    pub osc52: Osc52,
    /// Command run on Linux to raise the terminal app after a notification click, with
    /// `XDG_ACTIVATION_TOKEN` set in its environment (for example
    /// `["gapplication", "launch", "org.gnome.Terminal"]`). Unused on macOS, which runs
    /// `open -b $__CFBundleIdentifier`.
    pub raise_command: Vec<String>,
}

/// `[tabs]`: what the bottom bar calls the Tabs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct Tabs {
    /// A Tab's title, with `{index}`, `{icon}`, `{process}` and `{cwd}`. It overrides the preset.
    /// Without either it is `{index} {process}`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// A format that comes with `stead`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<TabPreset>,
    /// The icon of a program by its name, over the built-in ones. `conversation` is the
    /// conversation's Tab.
    pub icons: BTreeMap<String, String>,
}

/// A format for the titles of the Tabs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TabPreset {
    /// `{icon}`
    Compact,
    /// `{icon} {process}`
    #[serde(rename = "icon + name")]
    IconAndName,
    /// `{index} {icon} {process} {cwd}`
    Full,
}
