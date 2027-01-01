//! The Harnesses that Steady knows, in the answer to a
//! [`harness_list`](crate::request::RequestBody::HarnessList): which are installed, the
//! Harness profiles of each, and the models of a profile in the answer to a
//! [`model_list`](crate::request::RequestBody::ModelList).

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
    /// Opaque key identifying the Harness and home directory whose sessions this profile shares.
    /// Switching between profiles with different keys continues by Handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continuation_key: Option<String>,
    /// The billing account id whose quota this profile draws from, matching
    /// [`QuotaRecord::account`](crate::quota::QuotaRecord::account).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_account: Option<String>,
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

/// A model that a Harness profile offers, in the answer to a
/// [`model_list`](crate::request::RequestBody::ModelList).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ModelInfo {
    /// The Harness's id for the model, passed in `thread_create` and `thread_set_options`.
    pub id: String,
    /// What people call it.
    pub name: String,
    /// What the Harness says about it, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The effort levels the model takes, in order, if known. Empty means the model takes no
    /// effort level; omitted means Steady doesn't know which levels it takes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_levels: Option<Vec<String>>,
    /// The effort level the model uses by default, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_effort: Option<String>,
    /// Whether the profile's `hidden_models` hides this model.
    pub hidden: bool,
    /// Whether the profile's `favorite_models` marks this model as a favourite.
    pub favorite: bool,
    /// Whether this model comes from the profile's `custom_models`.
    pub custom: bool,
}

/// Why Steady has no model list for a profile, why the latest read failed, or why a generic ACP
/// list predates the profile's current settings.
///
/// Later work may add reasons, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ModelListReason {
    /// Generic ACP profiles only learn their models from an open session, and none has
    /// reported a list yet.
    NoSessionYet,
    /// Generic ACP profiles cannot be probed without opening a session, so the stored list
    /// predates a settings change or sign-in and stays in place until a new session opens.
    Stale,
    /// The profile can't be probed right now (for example its binary is missing or one of its
    /// secrets isn't set).
    ProfileUnavailable,
    /// Reading the list from the Harness failed.
    ReadFailed,
    /// Reading the list from the Harness took too long and was stopped.
    TimedOut,
}

/// Why Steady has no list, why the latest read failed, or why a generic ACP list is stale.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct ModelListError {
    /// Machine-readable reason.
    pub reason: ModelListReason,
    /// Human-readable explanation, with no secrets or raw Harness output.
    pub message: String,
}
