//! What Steady tells clients about a Project: one git repository on an Environment.

use serde::{Deserialize, Serialize};

use crate::string_id::string_id;

/// The [kind](crate::environment_index::IndexRecord::kind) of a Project record in the Environment
/// index. Its [key](crate::environment_index::IndexRecord::key) is the Project's [`ProjectId`],
/// and its value has the shape of [`Project`].
pub const PROJECT_RECORD_KIND: &str = "project";

string_id!(
    /// The id of a Project.
    ProjectId
);

/// A Project's metadata: one git repository on an Environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct Project {
    /// The Project's id.
    pub id: ProjectId,
    /// The absolute path of the repository's main working tree on the Environment.
    pub path: String,
    /// Its title, if one was set. Without one, clients show the directory's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Whether Steady found this repository under a Project root.
    pub found_by_root: bool,
    /// Whether the repository's directory is currently missing from disk.
    pub missing: bool,
    /// Its normalised remote URL (preferring `upstream`, then `origin`), for grouping Projects
    /// across Environments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
}
