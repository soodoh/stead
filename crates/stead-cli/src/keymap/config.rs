//! `keys.toml`: its typed form, its JSON Schema, and what can be wrong with it.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;

use super::action::Action;
use super::{ComposerMode, Context};

/// The action name that takes a key's binding away.
const NONE: &str = "none";

/// `keys.toml`. It parses from the file's text. [`Keymap::new`](super::Keymap::new) then checks
/// the keys in it.
///
/// Each context's table maps keys to action names: `"prefix N" = "new_thread"`. Keys in a
/// sequence have spaces between them, `prefix` stands for the prefix key, and `C-`, `A-` and `S-`
/// for Control, Alt and Shift.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct KeysConfig {
    /// The bindings to start from.
    pub preset: Preset,
    /// The prefix key, instead of the preset's own.
    pub prefix: Option<String>,
    /// Keys that act whatever has the focus.
    pub global: Bindings,
    /// Keys for the sidebar.
    pub sidebar: Bindings,
    /// Keys for the conversation.
    pub conversation: Bindings,
    /// Keys for the composer, by its mode.
    pub composer: ComposerBindings,
    /// Keys for a page, such as Needs you.
    pub page: Bindings,
    /// Keys for a popup.
    pub popup: Bindings,
    /// Keys for a focused Terminal. Its program gets every other key.
    pub terminal: Bindings,
    /// Holds `[[keys.command]]`.
    pub keys: KeysTable,
}

/// One context's keys and what each does.
pub type Bindings = BTreeMap<String, Remap>;

/// The composer's keys, by its mode.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ComposerBindings {
    /// Keys in vim's INSERT mode.
    pub insert: Bindings,
    /// Keys in vim's NORMAL mode.
    pub normal: Bindings,
    /// Keys in the emacs preset, which has no modes.
    pub emacs: Bindings,
}

/// The `[keys]` table.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct KeysTable {
    /// The user's own commands.
    pub command: Vec<KeyCommand>,
}

/// A `[[keys.command]]`: a command that a key runs, whatever has the focus.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyCommand {
    /// The key, such as `prefix g`.
    pub key: String,
    /// The command line.
    pub command: String,
    /// Where it runs.
    #[serde(default)]
    pub run: RunIn,
    /// What happens to that place once the command exits.
    #[serde(default)]
    pub on_exit: OnExit,
}

/// Where a [`KeyCommand`] runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunIn {
    /// In a popup over the current View.
    #[default]
    Popup,
    /// In a new Tab.
    Tab,
    /// In a new Pane of the current Tab.
    Split,
}

/// What happens once a [`KeyCommand`] exits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OnExit {
    /// Its place closes.
    #[default]
    Close,
    /// Its place stays, with the output.
    Keep,
}

/// The bindings a keymap starts from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    /// Alt chords, a `C-Space` prefix and a composer with vim's modes.
    #[default]
    Vim,
    /// A `C-z` prefix and a composer without modes. Alt stays free for editing.
    Emacs,
}

/// What `keys.toml` makes of a key: an action's name, or `"none"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remap {
    /// The key does this.
    Action(Action),
    /// The key does nothing in this context any more, so it falls through to the next.
    None,
}

impl<'de> Deserialize<'de> for Remap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = String::deserialize(deserializer)?;
        if name == NONE {
            return Ok(Self::None);
        }
        Action::all()
            .find(|action| action.name() == name)
            .map(Self::Action)
            .ok_or_else(|| serde::de::Error::custom(format_args!("unknown action `{name}`")))
    }
}

impl JsonSchema for Remap {
    fn schema_name() -> Cow<'static, str> {
        "Action".into()
    }

    fn schema_id() -> Cow<'static, str> {
        concat!(module_path!(), "::Remap").into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let names: Vec<_> = Action::all()
            .map(|action| (action.name(), action.description()))
            .chain([(NONE.to_owned(), "Take the binding away".to_owned())])
            .map(|(name, description)| json!({ "const": name, "description": description }))
            .collect();
        json_schema!({ "type": "string", "oneOf": names })
    }
}

impl KeysConfig {
    /// Every context's table.
    pub(super) fn tables(&self) -> [(Context, &Bindings); 9] {
        let composer = &self.composer;
        [
            (Context::Global, &self.global),
            (Context::Sidebar, &self.sidebar),
            (Context::Conversation, &self.conversation),
            (Context::Composer(ComposerMode::Insert), &composer.insert),
            (Context::Composer(ComposerMode::Normal), &composer.normal),
            (Context::Composer(ComposerMode::Emacs), &composer.emacs),
            (Context::Page, &self.page),
            (Context::Popup, &self.popup),
            (Context::Terminal, &self.terminal),
        ]
    }
}

impl FromStr for KeysConfig {
    type Err = KeysError;

    fn from_str(text: &str) -> Result<Self, KeysError> {
        toml::from_str(text).map_err(KeysError::Toml)
    }
}

/// Why a `keys.toml` is refused. None of it takes effect then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeysError {
    /// It isn't TOML, or it has a table, setting, action or value that doesn't exist.
    Toml(toml::de::Error),
    /// A key in it can't be bound.
    Key {
        /// Where it is, such as `[composer.insert]`.
        place: String,
        /// The key, as the file has it.
        key: String,
        /// What is wrong with it.
        problem: String,
    },
}

impl fmt::Display for KeysError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Toml(error) => write!(f, "{error}"),
            Self::Key {
                place,
                key,
                problem,
            } => write!(f, "{place} `{key}`: {problem}"),
        }
    }
}

impl std::error::Error for KeysError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Toml(error) => Some(error),
            Self::Key { .. } => None,
        }
    }
}
