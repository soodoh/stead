//! The Harnesses that Steady knows, in the answer to a
//! [`harness_list`](crate::request::RequestBody::HarnessList): which are installed, and the
//! Harness profiles of each.

use serde::{Deserialize, Serialize};

/// A Harness that Steady knows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct HarnessInfo {
    /// What settings call it. It is also the slug of the profile that it has by itself.
    pub id: String,
    /// What people call it.
    pub name: String,
    /// The binary it goes by on Steady's PATH. Where that is missing, this is the first one that a
    /// profile of it finds, such as at a `binary_path`.
    pub binary: HarnessBinary,
    /// The versions that Stead was tested with, for people, such as `1.5.0 to 1.6.4`. It is left
    /// out when Stead was tested with none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tested_versions: Option<String>,
    /// Whether a [`profile_sign_in`](crate::request::RequestBody::ProfileSignIn) can sign in to it.
    pub signs_in: bool,
    /// Its profiles: the one it has by itself or the one in the settings that takes that one's
    /// place, then the others in the settings, by their slugs. A profile whose Harness Steady
    /// doesn't know is in no list.
    pub profiles: Vec<HarnessProfileInfo>,
}

/// A Harness profile of a [`HarnessInfo`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct HarnessProfileInfo {
    /// Its slug.
    pub slug: String,
    /// Its name in the settings, if it has one there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether it is in the settings. Otherwise it is the one that the Harness has by itself.
    pub configured: bool,
    /// Whether the settings let Threads run under it.
    pub enabled: bool,
    /// The binary it runs.
    pub binary: HarnessBinary,
    /// The text that Stead adds to the Harness's own prompt in the Threads that run under it, for
    /// people to read. It is left out when Stead adds none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// Whether a Harness's binary is on the Environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessBinary {
    /// It is there.
    Found {
        /// Where: on PATH, or at the profile's `binary_path`.
        path: String,
        /// The version it says it is. It is left out when Steady couldn't find out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<String>,
        /// Whether that is one of the [versions](HarnessInfo::tested_versions) that Stead was
        /// tested with.
        tested: bool,
    },
    /// It isn't there.
    Missing {
        /// The name that isn't on PATH, or the path that has no program. It is left out for a
        /// Harness that has no binary until a profile names one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        looked_for: Option<String>,
    },
}
