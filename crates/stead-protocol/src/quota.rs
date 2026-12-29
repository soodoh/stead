//! Per-billing-account quota records published to the Environment index under
//! [`QUOTA_RECORD_KIND`].
//!
//! Steady aggregates quota from three kinds of [`QuotaSource`]: Harness reports
//! (`usage_limit` and rate-limit window events), periodic `agy usage` probes while an `agy`
//! profile is enabled, and configured `[usage.sources.<id>]` HTTP endpoints.

use serde::{Deserialize, Serialize};

use crate::Timestamp;

/// The [kind](crate::environment_index::IndexRecord::kind) of a quota record in the
/// Environment index. Its [key](crate::environment_index::IndexRecord::key) is the billing
/// account id (matching [`QuotaRecord::account`]), and its value has the shape of
/// [`QuotaRecord`].
pub const QUOTA_RECORD_KIND: &str = "quota";

/// Per-billing-account quota published to the Environment index under [`QUOTA_RECORD_KIND`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct QuotaRecord {
    /// The billing account id, matching the Environment index record's key:
    /// `profiles.<slug>.usage.account` when configured, or `<harness>:<home>` otherwise.
    pub account: String,
    /// Quota windows reported for this account (such as 5-hour, weekly, or monthly limits).
    #[serde(default)]
    pub windows: Vec<QuotaWindow>,
    /// Where the latest data for this record came from.
    pub source: QuotaSource,
    /// When the latest reading in this record was collected.
    pub updated_at: Timestamp,
    /// How long after `updated_at`, in seconds, before the reading is considered stale
    /// (twice the source's poll interval, or 15 minutes for Harness reports).
    pub stale_after_secs: u64,
    /// Whether the latest reading is older than `stale_after_secs`.
    #[serde(default)]
    pub stale: bool,
    /// Enabled profile slugs that bill to this account, sorted by slug.
    #[serde(default)]
    pub profiles: Vec<String>,
}

/// One usage window within a [`QuotaRecord`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct QuotaWindow {
    /// Window name, such as `"5h"`, `"7d"`, `"five_hour"`, or a model group name.
    pub name: String,
    /// How much of the window has been used. For percentage-only sources, `0.0..=100.0`.
    pub used: f64,
    /// The window's limit. For percentage-only sources, `100.0`.
    pub limit: f64,
    /// When the window resets, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<Timestamp>,
}

/// Where a [`QuotaRecord`] reading came from.
///
/// Later work may add sources, so matches outside this crate need a wildcard arm.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum QuotaSource {
    /// Reported by a running Harness adapter (`usage_limit` or rate-limit window events).
    Harness {
        /// The Harness id, such as `"claude"`.
        harness: String,
    },
    /// Collected by running `agy usage --output-format json`.
    AgyUsage,
    /// Collected from a configured `[usage.sources.<id>]` HTTP endpoint.
    Http {
        /// The source's id in `steady.toml`.
        id: String,
    },
}
