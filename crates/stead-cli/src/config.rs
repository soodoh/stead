//! This Device's own files: `config.toml`, which the user edits, and `client-state.json`, which
//! `stead` keeps for itself.
//!
//! - [`ClientFiles`] says where they are.
//! - [`LoadedConfig`] is what the text of a `config.toml` comes to, and [`schema`] its JSON Schema.
//! - [`ConfigFile`] follows the file on disk. It takes a new version whole or not at all, and
//!   edits the file in place.
//! - [`ClientStateFile`] reads and updates the client state.
//!
//! `steady.toml` is Steady's, and `environments.toml` is a file of its own. Neither is read here.

mod client_state;
mod edit;
mod files;
mod look;
mod settings;
pub(crate) mod value;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{Duration, Instant};

use toml_edit::de::Deserializer;

use crate::keymap::{Keymap, KeysError};
pub use client_state::{
    ClientState, ClientStateFile, Filters, FocusedPanes, PendingClick, ProjectKey, ThreadPanes,
    View,
};
pub use edit::Edit;
use files::Exclusive;
pub use files::{ClientFiles, Revision};
pub use look::{
    Chip, Chips, Color, HarnessLook, IndicatorPosition, ModeIndicator, ModeLook, Segment,
    SegmentName, Statusline, StatuslineStyle,
};
pub use settings::{
    CommandOutput, Config, Conversation, Diff, DiffLayout, FinishedTurns, Messages, Motion,
    NewThread, Osc52, Sidebar, SidebarGroup, Subagents, TabPreset, Tabs, Terminal, TerminalEdge,
    TerminalPanel, Thinking, ToolCalls, Usage, UsageFigure,
};
/// A TOML value, for [`Edit::set`].
pub use toml_edit::Value;

/// How often [`ConfigFile::poll`] looks at the file.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The JSON Schema of `config.toml`.
pub fn schema() -> schemars::Schema {
    schemars::schema_for!(Config)
}

/// What a `config.toml` comes to. It parses from the file's text, and only as a whole.
#[derive(Clone, Debug, Default)]
pub struct LoadedConfig {
    /// Every setting, with its default where the file doesn't have it.
    pub config: Config,
    /// The keymap that `[keys]` describes.
    pub keymap: Keymap,
    /// The settings in the file that this `stead` doesn't know. They do nothing, and an edit
    /// leaves them where they are.
    pub warnings: Vec<UnknownSetting>,
}

impl FromStr for LoadedConfig {
    type Err = ConfigError;

    fn from_str(text: &str) -> Result<Self, ConfigError> {
        let refused = |error| ConfigError::toml(text, error);
        let mut warnings = Vec::new();
        let config: Config =
            serde_ignored::deserialize(Deserializer::parse(text).map_err(refused)?, |path| {
                warnings.push(UnknownSetting {
                    path: path.to_string(),
                });
            })
            .map_err(refused)?;
        let keymap = Keymap::new(&config.keys).map_err(ConfigError::Keys)?;
        Ok(Self {
            config,
            keymap,
            warnings,
        })
    }
}

/// A setting in `config.toml` that this `stead` doesn't know.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownSetting {
    /// Where it is, such as `diff.colour`.
    pub path: String,
}

impl fmt::Display for UnknownSetting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown setting `{}`", self.path)
    }
}

/// Why a `config.toml` is refused. None of it takes effect then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigError {
    /// The file can't be read, for this reason.
    Unreadable(String),
    /// It isn't TOML, or a setting has a value it can't have. An unknown name in `[keys]` counts
    /// too.
    Toml {
        /// The line it is on, from 1.
        line: Option<usize>,
        /// What is wrong. It quotes the file, on several lines.
        error: toml_edit::de::Error,
    },
    /// A key in `[keys]` can't be bound.
    Keys(KeysError),
}

impl ConfigError {
    fn toml(text: &str, error: toml_edit::de::Error) -> Self {
        let line = |at: usize| text[..at].matches('\n').count() + 1;
        Self::Toml {
            line: error.span().map(|span| line(span.start)),
            error,
        }
    }

    /// The error on one line, for the bottom bar. [`Display`](fmt::Display) says more.
    pub fn summary(&self) -> String {
        let summary = match self {
            Self::Toml {
                line: Some(line),
                error,
            } => format!("line {line}: {}", error.message()),
            Self::Toml { line: None, error } => error.message().to_owned(),
            Self::Unreadable(_) | Self::Keys(_) => self.to_string(),
        };
        summary.trim().replace('\n', ", ")
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable(reason) => write!(f, "it can't be read: {reason}"),
            Self::Toml { error, .. } => write!(f, "{error}"),
            Self::Keys(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ConfigError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unreadable(_) => None,
            Self::Toml { error, .. } => Some(error),
            Self::Keys(error) => Some(error),
        }
    }
}

/// Why an edit wasn't written. The file is as it was.
#[derive(Debug)]
pub enum EditError {
    /// The file isn't at the revision that the edit was made for. Load it again, and look at
    /// what it says now.
    Conflict,
    /// The edit needs a table where the file has a value, at this path.
    NotATable(String),
    /// The file would be refused with the edit in it, or it is already and the edit doesn't
    /// mend it.
    Refused(ConfigError),
    /// The file couldn't be written.
    Io(io::Error),
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict => f.write_str("the file has changed"),
            Self::NotATable(path) => write!(f, "`{path}` is a value, not a table"),
            Self::Refused(error) => write!(f, "{error}"),
            Self::Io(error) => write!(f, "it can't be written: {error}"),
        }
    }
}

impl std::error::Error for EditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Conflict | Self::NotATable(_) => None,
            Self::Refused(error) => Some(error),
            Self::Io(error) => Some(error),
        }
    }
}

/// The `config.toml` on disk, and the last good version of it.
///
/// Without a file, every setting has its default. A version that is refused changes nothing:
/// [`current`](Self::current) stays the last good one, and [`error`](Self::error) says what is
/// wrong until the file is mended.
#[derive(Clone, Debug)]
pub struct ConfigFile {
    path: PathBuf,
    current: LoadedConfig,
    error: Option<ConfigError>,
    revision: Revision,
    /// The text at `revision`, as far as it could be read.
    text: String,
    next_poll: Option<Instant>,
}

impl ConfigFile {
    /// Loads the file at `path`.
    pub fn open(path: impl Into<PathBuf>) -> Self {
        let mut file = Self {
            path: path.into(),
            current: LoadedConfig::default(),
            error: None,
            revision: Revision::MISSING,
            text: String::new(),
            next_poll: None,
        };
        file.reload();
        file
    }

    /// Where the file is.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The last good version.
    pub fn current(&self) -> &LoadedConfig {
        &self.current
    }

    /// What is wrong with the version on disk, if it was refused.
    pub fn error(&self) -> Option<&ConfigError> {
        self.error.as_ref()
    }

    /// The version on disk when it was last looked at, good or not, for [`edit`](Self::edit).
    pub fn revision(&self) -> Revision {
        self.revision
    }

    /// The text of the version at [`revision`](Self::revision), good or not. It is empty for a file
    /// that is missing or that can't be read.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Watches the file: call it often, with the time. Every half second it
    /// [reloads](Self::reload), and it returns whether anything changed.
    ///
    /// It reads the file rather than wait for the system to report a change. That works the same
    /// for a file that is replaced, linked from somewhere else, or on a network drive.
    pub fn poll(&mut self, now: Instant) -> bool {
        if self.next_poll.is_some_and(|next| now < next) {
            return false;
        }
        self.next_poll = Some(now + POLL_INTERVAL);
        self.reload()
    }

    /// Looks at the file now. Returns whether [`current`](Self::current) or
    /// [`error`](Self::error) changed.
    pub fn reload(&mut self) -> bool {
        let text = match files::read(&self.path) {
            Ok(text) => text,
            Err(error) => {
                let error = Some(ConfigError::Unreadable(error.to_string()));
                let changed = self.error != error;
                self.error = error;
                self.revision = Revision::UNREADABLE;
                self.text.clear();
                return changed;
            }
        };
        let revision = Revision::of(text.as_deref());
        if revision == self.revision {
            return false;
        }
        self.revision = revision;
        self.text = text.unwrap_or_default();
        match self.text.parse() {
            Ok(loaded) => {
                self.current = loaded;
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
        true
    }

    /// The raw text on disk (empty if missing) and its revision, good or not, for
    /// [`replace`](Self::replace).
    pub fn read_text(&self) -> io::Result<(Revision, String)> {
        let text = files::read(&self.path)?;
        let revision = Revision::of(text.as_deref());
        Ok((revision, text.unwrap_or_default()))
    }

    /// Makes `edits` to the file, all or none, and takes the result over. Comments, the order of
    /// the settings and everything else in the file stay as they are.
    ///
    /// It writes only if the file is still at `base`, the [`revision`](Self::revision) that the
    /// edits were made for, and only if the result is a good `config.toml`. The file is made if
    /// it's missing.
    pub fn edit(&mut self, base: Revision, edits: &[Edit]) -> Result<(), EditError> {
        self.with_exclusive_at(base, |old| edit::apply(old, edits))
    }

    /// Replaces the whole text of the file and takes the result over.
    ///
    /// It writes only if the file is still at `base`, the [`revision`](Self::revision) that the
    /// new text was based on, and only if `text` is a good `config.toml`. The file is made if it's
    /// missing and `text` is non-empty.
    pub fn replace(&mut self, base: Revision, text: &str) -> Result<(), EditError> {
        self.with_exclusive_at(base, |_| Ok(text.to_owned()))
    }

    fn with_exclusive_at(
        &mut self,
        base: Revision,
        transform: impl FnOnce(&str) -> Result<String, EditError>,
    ) -> Result<(), EditError> {
        let file = Exclusive::open(&self.path).map_err(EditError::Io)?;
        let old = file.read().map_err(EditError::Io)?;
        if Revision::of(old.as_deref()) != base {
            return Err(EditError::Conflict);
        }
        let old = old.unwrap_or_default();
        let new = transform(&old)?;
        let loaded = new.parse().map_err(EditError::Refused)?;
        if new != old {
            file.write(&new).map_err(EditError::Io)?;
            self.revision = Revision::of(Some(&new));
        } else {
            self.revision = base;
        }
        self.text = new;
        self.current = loaded;
        self.error = None;
        Ok(())
    }
}
