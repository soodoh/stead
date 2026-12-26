//! What names, measures, and describes a Terminal. Its output, input and resizes go through
//! [`stream`](crate::stream#the-terminal-stream).

use std::num::NonZeroU16;

use serde::{Deserialize, Serialize};

use crate::layout::{SplitDirection, TabId, TabPosition};
use crate::project::ProjectId;
use crate::string_id::string_id;
use crate::thread_log::ThreadId;

/// The [kind](crate::environment_index::IndexRecord::kind) of a Terminal record in the
/// Environment index. Its [key](crate::environment_index::IndexRecord::key) is the Terminal's
/// [`TerminalId`], and its value has the shape of [`TerminalRecord`].
pub const TERMINAL_RECORD_KIND: &str = "terminal";

/// Maximum size in bytes of a [`TerminalInputFile`]: 8 MiB. Base64-encoded inside a JSON control
/// frame this stays well within [`MAX_FRAME_LEN`](crate::codec::MAX_FRAME_LEN) (16 MiB).
pub const MAX_INPUT_FILE_LEN: usize = 8 * 1024 * 1024;

/// Maximum length in bytes of [`TerminalInputFile::name`]: 128 bytes.
pub const MAX_INPUT_FILE_NAME_LEN: usize = 128;

string_id!(
    /// A Steady-assigned Terminal id.
    #[cfg_attr(feature = "json-schema", derive(schemars::JsonSchema))]
    TerminalId
);

/// A size in character cells: a Terminal's, or that of a View of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TerminalSize {
    /// How many columns wide it is.
    pub columns: NonZeroU16,
    /// How many rows high it is.
    pub rows: NonZeroU16,
}

impl TerminalSize {
    /// The size of `columns` by `rows`, or `None` when either is 0.
    pub fn new(columns: u16, rows: u16) -> Option<Self> {
        Some(Self {
            columns: NonZeroU16::new(columns)?,
            rows: NonZeroU16::new(rows)?,
        })
    }
}

/// What sort of Terminal it is.
///
/// Later work may add kinds, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TerminalKind {
    /// An interactive shell.
    Shell,
    /// A command run through the shell.
    Command,
    /// An ephemeral sign-in TUI for a Harness profile.
    SignIn,
}

/// What happens to a Terminal when its program exits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum TerminalOnExit {
    /// Stay open with its last screen, ready for Restart.
    #[default]
    Keep,
    /// Close automatically when the program exits.
    Close,
}

/// The program currently in a Terminal's PTY foreground process group.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ForegroundProgram {
    /// The foreground process's name.
    pub name: String,
    /// Whether it is the Terminal's own shell (the process the holder started).
    pub is_shell: bool,
}

/// Whether a Terminal is still running or has ended.
///
/// Later work may add states, so matches outside this crate need a wildcard arm.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TerminalState {
    /// Its program is running.
    Running,
    /// Its program has ended.
    Ended {
        /// Why it ended.
        reason: TerminalEndReason,
    },
}

/// Why a Terminal ended.
///
/// Later work may add reasons, so matches outside this crate need a wildcard arm.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TerminalEndReason {
    /// The program exited with an exit status code.
    Exited {
        /// The exit status code.
        code: i32,
    },
    /// The program was terminated by a signal.
    Signaled {
        /// The signal number.
        signal: i32,
    },
    /// Steady started its holder in a Restart, but couldn't serve it.
    SpawnFailed {
        /// Why it failed, for people rather than programs.
        message: String,
    },
    /// The Terminal's holder ended before it could report how the program did.
    HolderLost,
    /// An ephemeral Terminal ended automatically after 10 minutes with no View attached.
    IdleTimeout,
    /// The Terminal was explicitly closed.
    Closed,
}

/// A Terminal's metadata in the Environment index, under [`TERMINAL_RECORD_KIND`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TerminalRecord {
    /// The Terminal's id.
    pub id: TerminalId,
    /// The Project this Terminal belongs to, if any. Non-ephemeral Terminals always have one;
    /// ephemeral Terminals may belong to none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    /// The Thread this Terminal belongs to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    /// What sort of Terminal it is.
    pub kind: TerminalKind,
    /// Whether the Terminal is ephemeral (never in Open items, ends after 10 minutes with no
    /// View attached).
    pub ephemeral: bool,
    /// What happens when the Terminal's program exits.
    pub on_exit: TerminalOnExit,
    /// The title the program set via OSC 0 or OSC 2, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The Terminal's current working directory (OSC 7, else foreground process cwd, else its
    /// launch cwd).
    pub cwd: String,
    /// The program currently in the PTY's foreground process group, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_program: Option<ForegroundProgram>,
    /// The Terminal's current size in character cells.
    pub size: TerminalSize,
    /// Whether the Terminal is running or has ended, and why.
    pub state: TerminalState,
    /// Whether clients can attach to this Terminal. They can't when Steady can't speak to its
    /// holder, as during M2 to one of an incompatible version, which it leaves running.
    pub attachable: bool,
    /// How many times the program has rung the bell since the current process started.
    pub bell_count: u64,
    /// How much output Steady has seen from the current process, in bytes. The first output after
    /// a pause is counted at once, and more that follows within 10 seconds or so. A Restart starts
    /// it from 0 again.
    pub output_count: u64,
}

/// An 8-bit RGB colour in a [`TerminalPalette`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TerminalRgb {
    /// Red channel (0–255).
    pub r: u8,
    /// Green channel (0–255).
    pub g: u8,
    /// Blue channel (0–255).
    pub b: u8,
}

/// Whether a [`TerminalPalette`] has light text on a dark background or the other way round.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum TerminalColourScheme {
    /// Light text on a dark background.
    #[default]
    Dark,
    /// Dark text on a light background.
    Light,
}

/// The outer terminal's colours, sent with
/// [`RequestBody::TerminalPalette`](crate::request::RequestBody::TerminalPalette) so PTY holders
/// answer colour (`OSC 4`, `10`, `11`, `12`) and colour-scheme (`CSI ? 996 n`) queries with the
/// colours of the client that had the most recent input.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TerminalPalette {
    /// Default text colour (`OSC 10`).
    pub foreground: TerminalRgb,
    /// Default background colour (`OSC 11`).
    pub background: TerminalRgb,
    /// Optional cursor colour (`OSC 12`). When omitted, holders fall back to `foreground`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<TerminalRgb>,
    /// ANSI palette overrides starting at index 0 (typically the 16 ANSI colours, at most 256).
    /// Omitted entries keep the holder's default palette colours.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ansi: Vec<TerminalRgb>,
    /// Whether the outer terminal uses a dark or light colour scheme (`CSI ? 996 n`).
    pub scheme: TerminalColourScheme,
}

/// Parameters for [`RequestBody::TerminalOpen`](crate::request::RequestBody::TerminalOpen).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TerminalOpen {
    /// The Project this Terminal belongs to. Optional when `thread_id` belongs to a Project
    /// (inferred from the Thread) or when `ephemeral` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<ProjectId>,
    /// The Thread this Terminal belongs to. Required when `placement` is set; optional for
    /// ephemeral Terminals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    /// Working directory for the Terminal: an absolute path to a directory on this Environment.
    /// Defaults to the Thread's directory/Worktree, else the Project's root, else `$HOME`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Shell command string run via `terminal.shell -lc <command>`. When omitted, starts an
    /// interactive `terminal.shell`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// What happens when the Terminal's program exits (`keep` by default, or `close`).
    #[serde(default)]
    pub on_exit: TerminalOnExit,
    /// Optional input file written with mode `0600` in Steady's runtime directory, substituted as
    /// a shell-quoted path for `{file}` in `command`, and deleted when the Terminal ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_file: Option<TerminalInputFile>,
    /// Whether this Terminal is ephemeral: never stored in Open items, ignored by auto-archive,
    /// allowed to belong to no Project or Thread, and ended after 10 minutes with no View
    /// attached.
    #[serde(default)]
    pub ephemeral: bool,
    /// Where to place the Terminal in the Thread's layout. Required for non-ephemeral Terminals
    /// and forbidden for ephemeral Terminals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<TerminalOpenPlacement>,
}

/// An input file sent with [`RequestBody::TerminalOpen`](crate::request::RequestBody::TerminalOpen).
///
/// Steady writes it with mode `0600` in its runtime directory, substitutes its shell-quoted path
/// for `{file}` in `command`, and deletes it when the Terminal ends. A Restart runs the same command
/// again, but doesn't bring the file back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct TerminalInputFile {
    /// Suggested basename (at most [`MAX_INPUT_FILE_NAME_LEN`] bytes, no path separators, NULs,
    /// control characters, `.` or `..`), preserved as the temp file's suffix so editors and
    /// pagers recognise the extension.
    pub name: String,
    /// Raw file contents, carried on the wire as canonical standard RFC 4648 base64 (with `=`
    /// padding), at most [`MAX_INPUT_FILE_LEN`] bytes.
    #[serde(with = "base64_bytes")]
    #[cfg_attr(feature = "ts", ts(type = "string"))]
    pub bytes: Vec<u8>,
}

/// Where a new terminal Tab is inserted among a Thread's Tabs in
/// [`TerminalOpenPlacement::NewTab`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NewTabPosition {
    /// Right after the conversation Tab, before every other Tab.
    AfterConversation,
    /// Right after `tab_id`.
    After {
        /// The Tab to insert right after.
        tab_id: TabId,
    },
    /// After every other Tab.
    #[default]
    End,
}

impl From<NewTabPosition> for TabPosition {
    fn from(position: NewTabPosition) -> Self {
        match position {
            NewTabPosition::AfterConversation => Self::AfterConversation,
            NewTabPosition::After { tab_id } => Self::After(tab_id),
            NewTabPosition::End => Self::End,
        }
    }
}

impl From<TabPosition> for NewTabPosition {
    fn from(position: TabPosition) -> Self {
        match position {
            TabPosition::AfterConversation => Self::AfterConversation,
            TabPosition::After(tab_id) => Self::After { tab_id },
            TabPosition::End => Self::End,
        }
    }
}

/// Where [`RequestBody::TerminalOpen`](crate::request::RequestBody::TerminalOpen) places a
/// newly opened non-ephemeral Terminal in its Thread's layout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum TerminalOpenPlacement {
    /// In the conversation Tab's terminal Pane (and shows it).
    ConversationPane,
    /// In a new terminal Tab at `position`.
    NewTab {
        /// Where the new Tab goes among the Thread's Tabs. Defaults to [`NewTabPosition::End`].
        #[serde(default)]
        position: NewTabPosition,
    },
    /// Split from an existing Pane in a terminal Tab.
    Split {
        /// The Terminal whose Pane is split.
        terminal_id: TerminalId,
        /// Whether the new Pane goes beside or below `terminal_id`.
        direction: SplitDirection,
    },
}

/// Carries bytes as canonical, padded, standard base64 text.
mod base64_bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::de::{Deserialize, Deserializer, Error as _};
    use serde::ser::Serializer;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(D::Error::custom)
    }
}
