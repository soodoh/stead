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

/// Whether the owner trusts project-level pi files in a Project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
pub enum ProjectTrustDecision {
    /// Trust the Project's pi configuration (`--approve`).
    Trusted,
    /// Do not trust the Project's pi configuration (`--no-approve`).
    Untrusted,
}

impl ProjectTrustDecision {
    /// Whether this decision allows loading project-level pi files.
    pub const fn is_trusted(self) -> bool {
        matches!(self, Self::Trusted)
    }

    /// Converts a boolean trust flag (`true` = trusted, `false` = untrusted).
    pub const fn from_trusted(trusted: bool) -> Self {
        if trusted {
            Self::Trusted
        } else {
            Self::Untrusted
        }
    }
}

/// Where a Project's effective pi trust decision came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ProjectTrustSource {
    /// Saved in Stead for this Project (overrides `trust.json`).
    Stead,
    /// Inherited from a saved decision in pi's `trust.json` covering the Project root.
    PiTrustFile,
}

/// Effective and stored pi project-trust state for one Project.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ProjectTrust {
    /// The Project's id.
    pub project_id: ProjectId,
    /// Effective decision (`stored`, falling back to `pi_trust_file`), or `None` when undecided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<ProjectTrustDecision>,
    /// Where `decision` came from, when decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ProjectTrustSource>,
    /// Decision saved in Stead for this Project, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored: Option<ProjectTrustDecision>,
    /// Decision found in pi's `trust.json` across enabled pi profiles for the Project root, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pi_trust_file: Option<ProjectTrustDecision>,
}
