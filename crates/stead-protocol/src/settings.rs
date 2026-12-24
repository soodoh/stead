//! Steady's settings, as clients see them.
//!
//! The settings are in `steady.toml` on the Environment, and
//! [`settings_schema`](crate::request::RequestBody::SettingsSchema) gives that file's JSON
//! Schema. While something is wrong with the file, the
//! [Environment index](crate::environment_index) has one record that says what.

use serde::{Deserialize, Serialize};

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
