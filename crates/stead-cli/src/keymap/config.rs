//! `[keys]` in `config.toml`: its typed form, its JSON Schema, and what can be wrong with its keys.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::json;
use stead_protocol::request::Page;

use super::action::Action;
use super::{ComposerMode, Context};

/// The action name that takes a key's binding away.
const NONE: &str = "none";

/// What each key does.
///
/// Each context's table maps keys to action names: `"prefix N" = "new_thread"`. Keys in a
/// sequence have spaces between them, `prefix` stands for the prefix key, and `C-`, `A-` and `S-`
/// for Control, Alt and Shift.
// Reading it checks the names. `Keymap::new` checks the keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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
    /// Keys for the selected pending message above the composer.
    pub pending: Bindings,
    /// Keys for a page, such as Needs you or Usage.
    pub page: PageBindings,
    /// Keys for the diff View.
    pub diff: Bindings,
    /// Keys for a popup, and for a page's search field.
    pub popup: Bindings,
    /// Keys for a focused Terminal. Its program gets every other key.
    pub terminal: Bindings,
    /// Keys for a focused Terminal whose program has ended.
    pub ended_terminal: Bindings,
    /// Keys for resize mode.
    pub resize: Bindings,
    /// The user's own commands.
    pub command: Vec<KeyCommand>,
}

/// One context's keys and what each does.
pub type Bindings = BTreeMap<String, Remap>;

/// The composer's keys, by its mode.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ComposerBindings {
    /// Keys in vim's INSERT mode.
    pub insert: Bindings,
    /// Keys in vim's NORMAL mode.
    pub normal: Bindings,
    /// Keys in the emacs preset, which has no modes.
    pub emacs: Bindings,
}

/// The pages' keys: those of every page, and in a table of its own what is different on one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(default)]
pub struct PageBindings {
    /// Keys on every page.
    #[serde(flatten)]
    pub every: Bindings,
    /// Keys on the Workflows page.
    pub workflows: Bindings,
    /// Keys on the Pull requests page.
    pub pull_requests: Bindings,
    /// Keys on the Issues page.
    pub issues: Bindings,
    /// Keys on the Usage page.
    pub usage: Bindings,
    /// Keys in the Settings View.
    pub settings: Bindings,
}

// Not derived: serde's `flatten` would lose the line that a mistake is on.
impl<'de> Deserialize<'de> for PageBindings {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Tables;

        impl<'de> Visitor<'de> for Tables {
            type Value = PageBindings;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a table of keys")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PageBindings, A::Error> {
                let mut bindings = PageBindings::default();
                while let Some(name) = map.next_key::<String>()? {
                    match name.as_str() {
                        "workflows" => bindings.workflows = map.next_value()?,
                        "pull_requests" => bindings.pull_requests = map.next_value()?,
                        "issues" => bindings.issues = map.next_value()?,
                        "usage" => bindings.usage = map.next_value()?,
                        "settings" => bindings.settings = map.next_value()?,
                        _ => {
                            let remap = map.next_value()?;
                            bindings.every.insert(name, remap);
                        }
                    }
                }
                Ok(bindings)
            }
        }

        deserializer.deserialize_map(Tables)
    }
}

/// A `[[keys.command]]`: a command that a key runs, whatever has the focus.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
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

/// What `config.toml` makes of a key: an action's name, or `"none"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Remap {
    /// The key does this.
    Action(Action),
    /// The key does nothing in this context any more, so it falls through to the next.
    None,
}

impl Serialize for Remap {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Action(action) => serializer.serialize_str(&action.name()),
            Self::None => serializer.serialize_str(NONE),
        }
    }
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
    /// Every context's table. The one of every page comes before each page's own, which goes over
    /// it.
    pub(super) fn tables(&self) -> [(Context, &Bindings); 18] {
        let (composer, page) = (&self.composer, &self.page);
        [
            (Context::Global, &self.global),
            (Context::Sidebar, &self.sidebar),
            (Context::Conversation, &self.conversation),
            (Context::Composer(ComposerMode::Insert), &composer.insert),
            (Context::Composer(ComposerMode::Normal), &composer.normal),
            (Context::Composer(ComposerMode::Emacs), &composer.emacs),
            (Context::Pending, &self.pending),
            (Context::Page, &page.every),
            (Context::OnPage(Page::Workflows), &page.workflows),
            (Context::OnPage(Page::PullRequests), &page.pull_requests),
            (Context::OnPage(Page::Issues), &page.issues),
            (Context::OnPage(Page::Usage), &page.usage),
            (Context::Settings, &page.settings),
            (Context::Diff, &self.diff),
            (Context::Popup, &self.popup),
            (Context::Terminal, &self.terminal),
            (Context::EndedTerminal, &self.ended_terminal),
            (Context::Resize, &self.resize),
        ]
    }
}

/// Why a key in `[keys]` can't be bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeysError {
    /// Where it is, such as `[keys.composer.insert]`.
    pub place: String,
    /// The key, as the file has it.
    pub key: String,
    /// What is wrong with it.
    pub problem: String,
}

impl fmt::Display for KeysError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            place,
            key,
            problem,
        } = self;
        write!(f, "{place} `{key}`: {problem}")
    }
}

impl std::error::Error for KeysError {}
