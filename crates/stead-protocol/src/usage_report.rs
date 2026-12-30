//! Request and response types for [`usage_report`](crate::request::RequestBody::UsageReport):
//! Cost & tokens aggregation over an Environment's per-Turn usage records.
//!
//! Monetary amounts on the wire are in billionths of a US dollar (`*_nanos`, where
//! `1_000_000_000` is `$1.00`), matching Steady's stored per-Turn costs and keeping every figure
//! exact across JSON round-trips and multi-Environment merges.

use serde::{Deserialize, Serialize};

use crate::Timestamp;

/// The bucket size for a [`usage_report`](crate::request::RequestBody::UsageReport) timeline.
///
/// Later work may add bucket sizes, so matches outside this crate need a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum UsageBucket {
    /// One bucket per local clock hour in the requested time zone.
    Hour,
    /// One bucket per local calendar day in the requested time zone.
    Day,
}

/// Parameters of a [`usage_report`](crate::request::RequestBody::UsageReport) request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageReportRequest {
    /// Start of the reported time window (inclusive).
    pub start: Timestamp,
    /// End of the reported time window (exclusive). Must not be earlier than `start`.
    pub end: Timestamp,
    /// Size of each timeline bucket in [`time_zone`](Self::time_zone).
    pub bucket: UsageBucket,
    /// IANA time zone name (such as `"UTC"` or `"America/New_York"`) used to form hourly and
    /// daily buckets and [`UsageReport::by_day`] totals.
    pub time_zone: String,
    /// Optional Harness id filter (such as `["claude", "pi"]`). Empty includes every Harness.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<String>>"))]
    pub harnesses: Vec<String>,
    /// Optional Harness profile slug filter. Empty includes every profile.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<String>>"))]
    pub profiles: Vec<String>,
    /// Optional model name filter. Empty includes every model.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(feature = "ts", ts(optional, as = "Option<Vec<String>>"))]
    pub models: Vec<String>,
}

/// Aggregated Cost & tokens report for one Environment over a requested time window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageReport {
    /// Ordered time buckets covering `[start, end)` in the requested time zone.
    pub buckets: Vec<UsageBucketBoundary>,
    /// One timeline series per Harness with matching Turns, ordered by Harness id. Each series's
    /// [`points`](UsageHarnessSeries::points) aligns 1-to-1 with [`buckets`](Self::buckets).
    pub series: Vec<UsageHarnessSeries>,
    /// Overall totals across all matching Turns.
    pub totals: UsageTotals,
    /// Token totals broken down by token kind (input, cache read, cache write, output).
    pub tokens_by_type: UsageTokensByType,
    /// Cost totals broken down by token kind, plus any reported cost that could not be split.
    pub cost_by_type: UsageCostByType,
    /// Totals grouped by Harness id, ordered by Harness id.
    pub by_harness: Vec<UsageHarnessTotal>,
    /// Totals grouped by `(model, harness)`, ordered by `(model, harness)`.
    pub by_model: Vec<UsageModelTotal>,
    /// Totals grouped by local calendar day (`YYYY-MM-DD`) in the requested time zone, for days
    /// with at least one matching Turn, ordered chronologically.
    pub by_day: Vec<UsageDayTotal>,
    /// Estimated USD savings (in billionths of a USD) from prompt cache reads across priced
    /// Turns whose model has a published cache-read rate: `cache_read_tokens * (input - cache_read)`.
    pub cache_savings_nanos: u64,
    /// Number of matching Turns that had no usable reported cost and could not be estimated from
    /// the price table (either because the model had no entry or because the Turn ran at a known
    /// speed other than `standard`). Those Turns count in tokens only.
    pub unpriced_turns: u64,
}

/// One time bucket on the timeline axis, aligned to the requested time zone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageBucketBoundary {
    /// UTC instant at which this bucket begins (inclusive).
    pub start: Timestamp,
    /// UTC instant at which this bucket ends (exclusive).
    pub end: Timestamp,
    /// Local calendar date of this bucket in the requested time zone (`YYYY-MM-DD`).
    pub local_date: String,
    /// Local clock hour (`0..=23`) in the requested time zone, present only for
    /// [`UsageBucket::Hour`]. On a DST fall-back day, two adjacent buckets share the same
    /// `local_hour` and are distinguished by [`start`](Self::start).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_hour: Option<u8>,
}

/// One Harness's timeline across [`UsageReport::buckets`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageHarnessSeries {
    /// The Harness id (such as `"claude"` or `"pi"`).
    pub harness: String,
    /// One value per bucket in [`UsageReport::buckets`], in the same order.
    pub points: Vec<UsageBucketPoint>,
}

/// One bucket's aggregated tokens and cost for a single Harness.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageBucketPoint {
    /// Total processed tokens (input + cache read + cache write + output) in this bucket.
    pub tokens: u64,
    /// Total USD cost in billionths of a USD in this bucket.
    pub cost_nanos: u64,
}

/// Overall Turn, token, and cost totals for a [`UsageReport`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageTotals {
    /// Total matching Turns (including unpriced Turns).
    pub turns: u64,
    /// Total processed tokens across all four token kinds.
    pub tokens: u64,
    /// Total USD cost in billionths of a USD across priced Turns.
    pub cost_nanos: u64,
}

/// Token totals broken down by kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageTokensByType {
    /// Non-cached input tokens.
    pub input: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read: u64,
    /// Input tokens written to the prompt cache.
    pub cache_write: u64,
    /// Output tokens (including reasoning).
    pub output: u64,
}

/// Cost totals (in billionths of a USD) broken down by token kind, plus unsplit reported costs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageCostByType {
    /// Cost attributed to non-cached input tokens, in billionths of a USD.
    pub input_nanos: u64,
    /// Cost attributed to prompt cache-read tokens, in billionths of a USD.
    pub cache_read_nanos: u64,
    /// Cost attributed to prompt cache-write tokens, in billionths of a USD.
    pub cache_write_nanos: u64,
    /// Cost attributed to output tokens, in billionths of a USD.
    pub output_nanos: u64,
    /// Harness-reported cost that could not be apportioned across token types (because the model
    /// had no price-table entry or zero table-weighted tokens), in billionths of a USD.
    pub unsplit_nanos: u64,
}

/// Totals for one Harness in [`UsageReport::by_harness`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageHarnessTotal {
    /// The Harness id.
    pub harness: String,
    /// Matching Turns for this Harness.
    pub turns: u64,
    /// Total processed tokens for this Harness.
    pub tokens: u64,
    /// Total USD cost in billionths of a USD for this Harness.
    pub cost_nanos: u64,
}

/// Totals for one `(model, harness)` pair in [`UsageReport::by_model`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageModelTotal {
    /// The model name, or empty when the Harness reported none.
    pub model: String,
    /// The Harness id.
    pub harness: String,
    /// Matching Turns for this `(model, harness)` pair.
    pub turns: u64,
    /// Total processed tokens for this `(model, harness)` pair.
    pub tokens: u64,
    /// Total USD cost in billionths of a USD for this `(model, harness)` pair.
    pub cost_nanos: u64,
}

/// Totals for one local calendar day in [`UsageReport::by_day`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
pub struct UsageDayTotal {
    /// Local calendar date (`YYYY-MM-DD`) in the requested time zone.
    pub day: String,
    /// Matching Turns on this local day.
    pub turns: u64,
    /// Total processed tokens on this local day.
    pub tokens: u64,
    /// Total USD cost in billionths of a USD on this local day.
    pub cost_nanos: u64,
}
