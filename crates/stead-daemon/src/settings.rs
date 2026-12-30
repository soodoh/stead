//! Steady's settings, from `steady.toml`.
//!
//! Each feature has a [`Section`]: a Rust type that says what its settings are called, what
//! values they take and what they are without the file. The [`registry`] puts the sections
//! together, into the [schema](Registry::schema) of the whole file and into what
//! [loads](Registry::load) it.
//!
//! The file has three scopes:
//!
//! - its own keys, for the Environment;
//! - `[projects."<repo path>"]`, whose keys override the Environment's for one Project. Most
//!   settings are the Environment's alone, and a few are a Project's alone;
//! - `[profiles.<slug>]`, the Harness profiles, which nothing overrides.
//!
//! A file is taken whole or not at all. A key Steady doesn't know is no mistake: it stays in the
//! file, does nothing, and gives a [`Warning`]. Loading never changes the file.
//!
//! [`watch`] follows the file on disk, and tells features when their settings change. [`files`]
//! writes it, for the clients whose [`requests`] change the settings. Credentials that are in the
//! file itself go into the secret store, in [`secrets`].

use std::any::{Any, TypeId, type_name};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, LazyLock};

use toml_edit::Key;

pub(crate) mod atomic;
mod edit;
pub mod files;
mod load;
mod registry;
pub mod requests;
pub mod secrets;
pub mod sections;
pub(crate) mod status;
mod values;
pub mod watch;

pub use edit::RootExclusion;
pub use registry::{Builder, Registry, Section};
use sections::Profile;

/// This Steady's sections and renamed keys. A feature with settings adds its [`Section`] here.
pub fn registry() -> &'static Registry {
    static REGISTRY: LazyLock<Registry> = LazyLock::new(|| {
        Registry::builder()
            .section::<sections::EnvironmentIdentity>()
            .section::<sections::Listen>()
            .section::<sections::Web>()
            .section::<sections::Log>()
            .section::<sections::KeepAwake>()
            .section::<sections::Harness>()
            .section::<sections::Terminal>()
            .section::<sections::ProjectClones>()
            .section::<sections::ProjectRoots>()
            .section::<sections::Git>()
            .section::<sections::Threads>()
            .section::<sections::TextGeneration>()
            .section::<sections::Titles>()
            .section::<sections::Archive>()
            .section::<sections::Worktree>()
            .section::<sections::Usage>()
            .section::<sections::Notifications>()
            .section::<sections::Workflows>()
            .renamed("settle.after_days", "archive.after_days")
            .renamed("settle.on_pr_close", "archive.on_pr_close")
            .build()
    });
    &REGISTRY
}

/// The value of every registered [`Section`] in one scope.
type Values = HashMap<TypeId, Arc<dyn Any + Send + Sync>>;

/// What a `steady.toml` comes to: every setting, with its default where the file doesn't have it.
pub struct Settings {
    environment: Values,
    projects: BTreeMap<String, Values>,
    profiles: BTreeMap<String, Profile>,
    warnings: Vec<Warning>,
}

impl Settings {
    /// The Environment's settings in the section `S`.
    ///
    /// # Panics
    ///
    /// When `S` isn't in the [`Registry`] that loaded these.
    pub fn get<S: Section>(&self) -> &S {
        section(&self.environment)
    }

    /// The settings in the section `S` for the Project whose repository is at `repo_path`: its
    /// overrides, and the Environment's settings where it has none.
    ///
    /// # Panics
    ///
    /// When `S` isn't in the [`Registry`] that loaded these.
    pub fn for_project<S: Section>(&self, repo_path: &str) -> &S {
        section(self.projects.get(repo_path).unwrap_or(&self.environment))
    }

    /// The Harness profiles in the file, by their slugs.
    pub fn profiles(&self) -> &BTreeMap<String, Profile> {
        &self.profiles
    }

    /// What the file has that does nothing, or is out of date.
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }
}

fn section<S: Section>(values: &Values) -> &S {
    values
        .get(&TypeId::of::<S>())
        .and_then(|section| section.downcast_ref())
        .unwrap_or_else(|| panic!("{} is not a registered section", type_name::<S>()))
}

/// Something in `steady.toml` that the user should know of, though the file is good. Each `key`
/// is written as the file would, such as `projects."/code/stead".worktree.cleanup`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Warning {
    /// Steady doesn't know the key.
    UnknownKey {
        /// The key.
        key: String,
    },
    /// The key has a new name. The old one still works.
    RenamedKey {
        /// The key, by its old name.
        key: String,
        /// Its new name.
        new: String,
    },
    /// The key has a new name, and the file has that too. The old one does nothing.
    ReplacedKey {
        /// The key, by its old name.
        key: String,
        /// Its new name.
        new: String,
    },
    /// The key is among a Project's overrides, but only the Environment has that setting.
    EnvironmentOnly {
        /// The key.
        key: String,
    },
    /// The key is among the Environment's settings, but only Projects have that setting.
    ProjectOnly {
        /// The key.
        key: String,
    },
    /// The option is in `threads.default_model.options`, and the profile's Harness can't have it.
    UnusableOption {
        /// The key.
        key: String,
        /// Why the Harness can't have it.
        reason: String,
    },
    /// The overrides are for a repository that is no Project here.
    UnmatchedProject {
        /// The repository's path.
        repo_path: String,
    },
}

impl Warning {
    /// For the option `id` of the `threads.default_model` that `scope` has: nothing for the
    /// Environment's, and the key of a Project's overrides.
    pub(crate) fn unusable_option(scope: Option<&str>, id: &str, reason: String) -> Self {
        let scope = scope.map(|scope| format!("{scope}.")).unwrap_or_default();
        let id = Key::new(id);
        Self::UnusableOption {
            key: format!("{scope}threads.default_model.options.{id}"),
            reason,
        }
    }
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownKey { key } => write!(f, "unknown setting `{key}`"),
            Self::RenamedKey { key, new } => write!(f, "`{key}` is now called `{new}`"),
            Self::ReplacedKey { key, new } => {
                write!(f, "`{key}` is ignored, because `{new}` replaces it")
            }
            Self::EnvironmentOnly { key } => {
                write!(f, "`{key}` is ignored, because a Project can't override it")
            }
            Self::ProjectOnly { key } => write!(
                f,
                "`{key}` is ignored, because it only goes under `[projects.\"<repo path>\"]`"
            ),
            Self::UnusableOption { key, reason } => {
                write!(f, "`{key}` is ignored, because {reason}")
            }
            Self::UnmatchedProject { repo_path } => {
                write!(f, "no Project has its repository at `{repo_path}`")
            }
        }
    }
}

/// Why a `steady.toml` is refused. None of it takes effect then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsError {
    /// The line it is on, from 1, if it is on one.
    pub line: Option<usize>,
    /// What is wrong, on one line.
    pub message: String,
}

impl SettingsError {
    /// The longest message, in bytes. A message can quote a value from the file, however long
    /// that is.
    const MAX_MESSAGE_LEN: usize = 1024;

    fn new(line: Option<usize>, message: &str) -> Self {
        let mut message = message.trim().replace('\n', ", ");
        if message.len() > Self::MAX_MESSAGE_LEN {
            message.truncate(message.floor_char_boundary(Self::MAX_MESSAGE_LEN));
            message.push('…');
        }
        Self { line, message }
    }
}

impl fmt::Display for SettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(line) = self.line {
            write!(f, "line {line}: ")?;
        }
        f.write_str(&self.message)
    }
}

impl std::error::Error for SettingsError {}
