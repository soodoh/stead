//! Steady's settings, as clients see them.
//!
//! The settings are in `steady.toml` on the Environment, and
//! [`settings_schema`](crate::request::RequestBody::SettingsSchema) gives that file's JSON
//! Schema. While something is wrong with the file, the
//! [Environment index](crate::environment_index) has one record that says what.
//!
//! # Changing them
//!
//! A client asks for the [`settings_text`](crate::request::RequestBody::SettingsText) and its
//! [`SettingsRevision`], then sends [`SettingsEdit`]s or a whole new text for that revision. When
//! the file has changed since, whoever changed it, Steady refuses with
//! [`ErrorCode::SettingsConflict`](crate::request::ErrorCode::SettingsConflict), and the client
//! asks for the text again. The new settings apply a moment later, as after any other change to
//! the file.
//!
//! # Secrets
//!
//! A credential can be in the file itself, or the file can refer to it: `{ env = "VARIABLE" }` is
//! a variable of Steady's own environment, and `{ secret = "name" }` a secret in Steady's secret
//! store. Clients set, list and remove secrets there, but can't read one.
//!
//! When the file has a credential itself, in a setting that the schema marks with `x-sensitive`,
//! Steady moves it into the store and leaves a reference in its place. That goes for what clients
//! send, too, so the text after an edit isn't always the one that was sent.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::string_id::string_id;

/// The [kind](crate::environment_index::IndexRecord::kind) of the record that says what is wrong
/// with the settings.
pub const SETTINGS_STATUS_KIND: &str = "settings_status";

/// The [key](crate::environment_index::IndexRecord::key) of that record, the only one of its
/// kind.
pub const SETTINGS_STATUS_KEY: &str = "steady.toml";

/// The value of the [`SETTINGS_STATUS_KIND`] record. The Environment index has it only while
/// `steady.toml` is refused. Steady goes on with the settings from before then, or with the
/// defaults if it started with the file like that.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct SettingsStatus {
    /// The file's path on the Environment.
    pub file: String,
    /// The line the mistake is on, from 1, when it is on one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    /// What is wrong, on one line, for people rather than programs.
    pub message: String,
}

string_id! {
    /// One version of `steady.toml`: a hash of the file's bytes. Without a file, it is that of an
    /// empty one. Clients only pass it back.
    SettingsRevision
}

/// The longest `steady.toml` that clients can read or write, in bytes: 2 MiB. However much of it
/// JSON escapes, it then fits in one frame.
pub const MAX_SETTINGS_LEN: usize = 2 * 1024 * 1024;

/// One change to `steady.toml`. Comments, the order of the settings and everything else in the
/// file stay as they are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SettingsEdit {
    /// Sets a key. The tables around it are made if they are missing, a Harness profile among
    /// them.
    Set {
        /// Whose setting it is.
        scope: SettingsScope,
        /// The key's names, from the outermost table of the scope to the key itself, such as
        /// `["worktree", "cleanup"]`.
        key: Vec<String>,
        /// The value. TOML has no `null`, so it can't have one anywhere.
        value: Value,
    },
    /// Takes a key or a whole table out of the file, so that the default applies again, or the
    /// Environment's value for a Project. It does nothing when the file doesn't have the key.
    Clear {
        /// Whose setting it is.
        scope: SettingsScope,
        /// The key's names, as in [`Set`](Self::Set).
        key: Vec<String>,
    },
    /// Adds a Harness profile with nothing in it. A [`Set`](Self::Set) after it in the same
    /// request fills it in.
    AddProfile {
        /// Its slug, which isn't blank.
        slug: String,
    },
    /// Gives a Harness profile another slug, also where other settings in the file name it. It
    /// goes on running the same Harness, so when only the old slug says which, that becomes its
    /// `harness`.
    RenameProfile {
        /// The slug it has.
        from: String,
        /// The slug it gets, which isn't blank.
        to: String,
    },
    /// Takes a Harness profile out of the file.
    RemoveProfile {
        /// Its slug.
        slug: String,
    },
    /// An edit of a kind this build doesn't know. It still decodes, so that Steady can refuse
    /// it rather than close the connection.
    #[serde(other)]
    Unsupported,
}

/// Whose setting a [`SettingsEdit`] changes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SettingsScope {
    /// The Environment's.
    Environment,
    /// A Project's, which overrides the Environment's.
    Project {
        /// The absolute path of the Project's repository.
        repo_path: String,
    },
    /// A Harness profile's.
    Profile {
        /// The profile's slug.
        slug: String,
    },
    /// A scope this build doesn't know. It still decodes, so that Steady can refuse the edit
    /// rather than close the connection.
    #[serde(other)]
    Unsupported,
}

/// The longest name a secret may be given, in bytes of UTF-8.
pub const MAX_SECRET_NAME_LEN: usize = 256;

/// The longest secret a client may put in the store, in bytes of UTF-8: 64 KiB.
pub const MAX_SECRET_LEN: usize = 64 * 1024;

/// What the names of Steady's own secrets start with. Clients can neither see nor change those,
/// and settings can't refer to them.
pub const RESERVED_SECRET_PREFIX: &str = "steady.";

/// The value of a secret. Its `Debug` form doesn't give it away.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(transparent)]
pub struct SecretText(pub String);

impl fmt::Debug for SecretText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretText(…)")
    }
}
