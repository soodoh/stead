//! Cost & tokens aggregation for [`usage_report`](stead_protocol::request::RequestBody::UsageReport).
//!
//! SQL stays thin ([`turn_usage::in_range`]): bucketing in
//! the caller's IANA time zone, filtering, pricing, reported-cost apportionment, and cache-savings
//! math all live in the pure [`aggregate`] function.

use std::collections::BTreeMap;

use jiff::civil::Date;
use jiff::tz::{AmbiguousOffset, TimeZone};
use rusqlite::Connection;
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, RequestError, ResponseBody};
use stead_protocol::usage_report::{
    UsageBucket, UsageBucketBoundary, UsageBucketPoint, UsageCostByType, UsageDayTotal,
    UsageHarnessSeries, UsageHarnessTotal, UsageModelTotal, UsageReport, UsageReportRequest,
    UsageTokensByType, UsageTotals,
};

use crate::database::turn_usage::{self, TurnUsageRow};
use crate::prices::{self, ModelPrice};

/// Maximum number of timeline buckets a single `usage_report` may produce.
///
/// Covers more than a year of hourly buckets or 27 years of daily buckets while bounding work and
/// memory on adversarial time windows.
pub const MAX_BUCKETS: usize = 10_000;

const HOUR_MS: i64 = 3_600_000;

/// Answers a [`usage_report`](stead_protocol::request::RequestBody::UsageReport) read from `db`.
///
/// Validates the request (time zone, range, and bucket count) before reading SQLite so malformed
/// requests fail immediately without scanning `turn_usage`.
pub fn answer(connection: &Connection, request: &UsageReportRequest) -> rusqlite::Result<Outcome> {
    let plan = match build_plan(request) {
        Ok(plan) => plan,
        Err(error) => return Ok(Outcome::Error(error)),
    };
    if plan.buckets.is_empty() {
        return Ok(Outcome::Result(ResponseBody::UsageReport {
            report: Box::new(UsageReport::default()),
        }));
    }
    let rows = turn_usage::in_range(connection, request.start, request.end)?;
    let report = aggregate_with_plan(&rows, request, plan.buckets, prices::lookup);
    Ok(Outcome::Result(ResponseBody::UsageReport {
        report: Box::new(report),
    }))
}

/// Pure aggregation core: buckets, filters, and prices `rows` according to `request` using
/// `lookup_price` for models without a usable Harness-reported USD cost (and for reported-cost
/// by-type apportionment and cache savings).
pub fn aggregate(
    rows: &[TurnUsageRow],
    request: &UsageReportRequest,
    lookup_price: impl Fn(&str) -> Option<ModelPrice>,
) -> Result<UsageReport, RequestError> {
    let plan = build_plan(request)?;
    if plan.buckets.is_empty() {
        return Ok(UsageReport::default());
    }
    Ok(aggregate_with_plan(
        rows,
        request,
        plan.buckets,
        lookup_price,
    ))
}

struct ReportPlan {
    buckets: Vec<UsageBucketBoundary>,
}

fn build_plan(request: &UsageReportRequest) -> Result<ReportPlan, RequestError> {
    let tz = TimeZone::get(&request.time_zone).map_err(|_| RequestError {
        code: ErrorCode::InvalidTimeZone,
        message: format!("unknown IANA time zone {:?}", request.time_zone),
    })?;
    if request.end < request.start {
        return Err(invalid_time_range("end must not be earlier than start"));
    }
    if request.start == request.end {
        return Ok(ReportPlan {
            buckets: Vec::new(),
        });
    }
    let buckets = build_buckets(request.start, request.end, request.bucket, &tz)?;
    Ok(ReportPlan { buckets })
}

fn aggregate_with_plan(
    rows: &[TurnUsageRow],
    request: &UsageReportRequest,
    buckets: Vec<UsageBucketBoundary>,
    lookup_price: impl Fn(&str) -> Option<ModelPrice>,
) -> UsageReport {
    let bucket_count = buckets.len();
    let mut totals = UsageTotals::default();
    let mut tokens_by_type = UsageTokensByType::default();
    let mut cost_by_type = UsageCostByType::default();
    let mut cache_savings_nanos = 0_u64;
    let mut unpriced_turns = 0_u64;

    let mut series_map: BTreeMap<String, Vec<UsageBucketPoint>> = BTreeMap::new();
    let mut harness_map: BTreeMap<String, UsageTotals> = BTreeMap::new();
    let mut model_map: BTreeMap<(String, String), UsageTotals> = BTreeMap::new();
    let mut day_map: BTreeMap<String, UsageTotals> = BTreeMap::new();

    for row in rows {
        if !matches_request(row, request) {
            continue;
        }
        let bucket_idx = buckets.partition_point(|bucket| bucket.end <= row.ended_at);
        debug_assert!(
            bucket_idx < buckets.len()
                && buckets[bucket_idx].start <= row.ended_at
                && row.ended_at < buckets[bucket_idx].end,
            "every timestamp in [start, end) must fall inside a generated bucket"
        );
        let Some(bucket) = buckets.get(bucket_idx) else {
            continue;
        };

        let row_tokens = row
            .input_tokens
            .saturating_add(row.cache_read_tokens)
            .saturating_add(row.cache_write_tokens)
            .saturating_add(row.output_tokens);
        let priced = price_turn(row, &lookup_price);

        totals.turns = totals.turns.saturating_add(1);
        totals.tokens = totals.tokens.saturating_add(row_tokens);
        totals.cost_nanos = totals.cost_nanos.saturating_add(priced.total_nanos);

        tokens_by_type.input = tokens_by_type.input.saturating_add(row.input_tokens);
        tokens_by_type.cache_read = tokens_by_type
            .cache_read
            .saturating_add(row.cache_read_tokens);
        tokens_by_type.cache_write = tokens_by_type
            .cache_write
            .saturating_add(row.cache_write_tokens);
        tokens_by_type.output = tokens_by_type.output.saturating_add(row.output_tokens);

        cost_by_type.input_nanos = cost_by_type
            .input_nanos
            .saturating_add(priced.by_type.input_nanos);
        cost_by_type.cache_read_nanos = cost_by_type
            .cache_read_nanos
            .saturating_add(priced.by_type.cache_read_nanos);
        cost_by_type.cache_write_nanos = cost_by_type
            .cache_write_nanos
            .saturating_add(priced.by_type.cache_write_nanos);
        cost_by_type.output_nanos = cost_by_type
            .output_nanos
            .saturating_add(priced.by_type.output_nanos);
        cost_by_type.unsplit_nanos = cost_by_type
            .unsplit_nanos
            .saturating_add(priced.by_type.unsplit_nanos);

        cache_savings_nanos = cache_savings_nanos.saturating_add(priced.cache_savings_nanos);
        if !priced.is_priced {
            unpriced_turns = unpriced_turns.saturating_add(1);
        }

        let series_points = series_map
            .entry(row.harness.clone())
            .or_insert_with(|| vec![UsageBucketPoint::default(); bucket_count]);
        series_points[bucket_idx].tokens =
            series_points[bucket_idx].tokens.saturating_add(row_tokens);
        series_points[bucket_idx].cost_nanos = series_points[bucket_idx]
            .cost_nanos
            .saturating_add(priced.total_nanos);

        add_totals(
            harness_map.entry(row.harness.clone()).or_default(),
            row_tokens,
            priced.total_nanos,
        );
        add_totals(
            model_map
                .entry((row.model.clone(), row.harness.clone()))
                .or_default(),
            row_tokens,
            priced.total_nanos,
        );
        add_totals(
            day_map.entry(bucket.local_date.clone()).or_default(),
            row_tokens,
            priced.total_nanos,
        );
    }

    let series = series_map
        .into_iter()
        .map(|(harness, points)| UsageHarnessSeries { harness, points })
        .collect();
    let by_harness = harness_map
        .into_iter()
        .map(|(harness, acc)| UsageHarnessTotal {
            harness,
            turns: acc.turns,
            tokens: acc.tokens,
            cost_nanos: acc.cost_nanos,
        })
        .collect();
    let by_model = model_map
        .into_iter()
        .map(|((model, harness), acc)| UsageModelTotal {
            model,
            harness,
            turns: acc.turns,
            tokens: acc.tokens,
            cost_nanos: acc.cost_nanos,
        })
        .collect();
    let by_day = day_map
        .into_iter()
        .map(|(day, acc)| UsageDayTotal {
            day,
            turns: acc.turns,
            tokens: acc.tokens,
            cost_nanos: acc.cost_nanos,
        })
        .collect();

    UsageReport {
        buckets,
        series,
        totals,
        tokens_by_type,
        cost_by_type,
        by_harness,
        by_model,
        by_day,
        cache_savings_nanos,
        unpriced_turns,
    }
}

fn add_totals(acc: &mut UsageTotals, tokens: u64, cost_nanos: u64) {
    acc.turns = acc.turns.saturating_add(1);
    acc.tokens = acc.tokens.saturating_add(tokens);
    acc.cost_nanos = acc.cost_nanos.saturating_add(cost_nanos);
}

fn matches_request(row: &TurnUsageRow, request: &UsageReportRequest) -> bool {
    row.ended_at >= request.start
        && row.ended_at < request.end
        && (request.harnesses.is_empty() || request.harnesses.iter().any(|h| h == &row.harness))
        && (request.profiles.is_empty() || request.profiles.iter().any(|p| p == &row.profile))
        && (request.models.is_empty() || request.models.iter().any(|m| m == &row.model))
}

struct TurnPricing {
    is_priced: bool,
    total_nanos: u64,
    by_type: UsageCostByType,
    cache_savings_nanos: u64,
}

fn price_turn(
    row: &TurnUsageRow,
    lookup_price: &impl Fn(&str) -> Option<ModelPrice>,
) -> TurnPricing {
    if let Some(reported_nanos) = reported_usd_nanos(row) {
        let price = lookup_price(&row.model);
        let by_type = if reported_nanos == 0 {
            UsageCostByType::default()
        } else if let Some(price) = price {
            let weights = token_cost_weights(row, price);
            let weight_sum: f64 = weights.iter().sum();
            if weight_sum.is_finite() && weight_sum > 0.0 {
                let [
                    input_nanos,
                    cache_read_nanos,
                    cache_write_nanos,
                    output_nanos,
                ] = apportion_nanos(reported_nanos, weights);
                UsageCostByType {
                    input_nanos,
                    cache_read_nanos,
                    cache_write_nanos,
                    output_nanos,
                    unsplit_nanos: 0,
                }
            } else {
                UsageCostByType {
                    unsplit_nanos: reported_nanos,
                    ..UsageCostByType::default()
                }
            }
        } else {
            UsageCostByType {
                unsplit_nanos: reported_nanos,
                ..UsageCostByType::default()
            }
        };
        let cache_savings_nanos = price.map_or(0, |price| {
            compute_cache_savings(row.cache_read_tokens, price)
        });
        return TurnPricing {
            is_priced: true,
            total_nanos: reported_nanos,
            by_type,
            cache_savings_nanos,
        };
    }

    // A Turn with a known speed other than `standard` and no reported cost is never estimated,
    // and counts as unpriced (tokens only).
    if !is_standard_or_unknown_speed(&row.speed) {
        return TurnPricing {
            is_priced: false,
            total_nanos: 0,
            by_type: UsageCostByType::default(),
            cache_savings_nanos: 0,
        };
    }

    let Some(price) = lookup_price(&row.model) else {
        return TurnPricing {
            is_priced: false,
            total_nanos: 0,
            by_type: UsageCostByType::default(),
            cache_savings_nanos: 0,
        };
    };

    let weights = token_cost_weights(row, price);
    let total_nanos = usd_to_nanos(weights.iter().sum());
    let [
        input_nanos,
        cache_read_nanos,
        cache_write_nanos,
        output_nanos,
    ] = apportion_nanos(total_nanos, weights);
    let cache_savings_nanos = compute_cache_savings(row.cache_read_tokens, price);

    TurnPricing {
        is_priced: true,
        total_nanos,
        by_type: UsageCostByType {
            input_nanos,
            cache_read_nanos,
            cache_write_nanos,
            output_nanos,
            unsplit_nanos: 0,
        },
        cache_savings_nanos,
    }
}

fn reported_usd_nanos(row: &TurnUsageRow) -> Option<u64> {
    let nanos = row.cost_nanos?;
    let is_usd = row
        .cost_currency
        .as_deref()
        .is_none_or(|currency| currency.eq_ignore_ascii_case("USD"));
    is_usd.then_some(nanos)
}

fn is_standard_or_unknown_speed(speed: &str) -> bool {
    speed.is_empty() || speed.eq_ignore_ascii_case("standard")
}

/// Estimated USD cost of each token kind `[input, cache_read, cache_write, output]`.
///
/// An unpublished `cache_read` or `cache_write` rate (`None`) falls back to `price.input` rather
/// than `0.0` (which would falsely treat unpriced cache tokens as free). An explicit `Some(0.0)`
/// is respected as free.
fn token_cost_weights(row: &TurnUsageRow, price: ModelPrice) -> [f64; 4] {
    [
        row.input_tokens as f64 * price.input,
        row.cache_read_tokens as f64 * price.cache_read.unwrap_or(price.input),
        row.cache_write_tokens as f64 * price.cache_write.unwrap_or(price.input),
        row.output_tokens as f64 * price.output,
    ]
}

/// Cache savings in billionths of a USD: `cache_read_tokens * (input - cache_read)`.
///
/// Returns `0` when the model has no published `cache_read` rate (`None`) or when `cache_read`
/// is not cheaper than `input`.
fn compute_cache_savings(cache_read_tokens: u64, price: ModelPrice) -> u64 {
    if cache_read_tokens == 0 {
        return 0;
    }
    let Some(cache_read_rate) = price.cache_read else {
        return 0;
    };
    let delta = price.input - cache_read_rate;
    if !(delta.is_finite() && delta > 0.0) {
        return 0;
    }
    usd_to_nanos(cache_read_tokens as f64 * delta)
}

/// Apportions `total` nanos across 4 token kinds in proportion to `weights` using the largest
/// remainder (Hamilton) method so that the returned parts always sum to `total` and zero-weight
/// kinds stay `0`.
fn apportion_nanos(total: u64, weights: [f64; 4]) -> [u64; 4] {
    if total == 0 {
        return [0; 4];
    }
    let sum: f64 = weights.iter().sum();
    if !(sum.is_finite() && sum > 0.0) {
        return [0; 4];
    }
    let mut parts = [0_u64; 4];
    let mut remainders = [0.0_f64; 4];
    let mut allocated = 0_u64;
    for i in 0..4 {
        if weights[i] > 0.0 {
            let exact = (total as f64) * (weights[i] / sum);
            let floored = floor_to_u64(exact).min(total);
            parts[i] = floored;
            remainders[i] = (exact - (floored as f64)).max(0.0);
            allocated = allocated.saturating_add(floored);
        }
    }
    let mut order = [0_usize, 1, 2, 3];
    if allocated < total {
        let mut leftover = total - allocated;
        order.sort_by(|&a, &b| {
            remainders[b]
                .total_cmp(&remainders[a])
                .then_with(|| weights[b].total_cmp(&weights[a]))
                .then_with(|| a.cmp(&b))
        });
        while leftover > 0 {
            let mut progressed = false;
            for &idx in &order {
                if weights[idx] > 0.0 && leftover > 0 {
                    parts[idx] = parts[idx].saturating_add(1);
                    leftover -= 1;
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
    } else if allocated > total {
        let mut excess = allocated - total;
        order.sort_by(|&a, &b| {
            remainders[a]
                .total_cmp(&remainders[b])
                .then_with(|| weights[a].total_cmp(&weights[b]))
                .then_with(|| b.cmp(&a))
        });
        while excess > 0 {
            let mut progressed = false;
            for &idx in &order {
                if parts[idx] > 0 && excess > 0 {
                    parts[idx] -= 1;
                    excess -= 1;
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
    }
    parts
}

fn usd_to_nanos(usd: f64) -> u64 {
    if !usd.is_finite() || usd <= 0.0 {
        return 0;
    }
    let nanos = (usd * 1e9).round();
    if nanos >= 18_446_744_073_709_551_616.0 {
        return u64::MAX;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "nanos is finite, non-negative, and strictly below 2^64"
    )]
    {
        nanos as u64
    }
}

fn floor_to_u64(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let floored = value.floor();
    if floored >= 18_446_744_073_709_551_616.0 {
        return u64::MAX;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "floored is finite, non-negative, and strictly below 2^64"
    )]
    {
        floored as u64
    }
}

fn build_buckets(
    start: Timestamp,
    end: Timestamp,
    bucket: UsageBucket,
    tz: &TimeZone,
) -> Result<Vec<UsageBucketBoundary>, RequestError> {
    let start_jiff = to_jiff_ts(start)?;
    let end_jiff = to_jiff_ts(end)?;
    match bucket {
        UsageBucket::Day => build_daily_buckets(start_jiff, end_jiff, tz),
        UsageBucket::Hour => build_hourly_buckets(start_jiff, end_jiff, tz),
    }
}

fn build_daily_buckets(
    start: jiff::Timestamp,
    end: jiff::Timestamp,
    tz: &TimeZone,
) -> Result<Vec<UsageBucketBoundary>, RequestError> {
    let last_ms = end
        .as_millisecond()
        .checked_sub(1)
        .ok_or_else(|| invalid_time_range("time window is outside the representable range"))?;
    let last_instant = jiff::Timestamp::from_millisecond(last_ms)
        .map_err(|_| invalid_time_range("time window is outside the representable range"))?;

    let first_date = tz.to_datetime(start).date();
    let last_date = tz.to_datetime(last_instant).date();

    let mut buckets = Vec::new();
    let mut date = first_date;
    loop {
        let day_start = start_of_day(date, tz)?;
        let next_date = date.tomorrow().map_err(|_| {
            invalid_time_range("daily bucket extends past the representable calendar")
        })?;
        let day_end = start_of_day(next_date, tz)?;
        if day_start < day_end {
            if buckets.len() >= MAX_BUCKETS {
                return Err(too_many_buckets());
            }
            buckets.push(UsageBucketBoundary {
                start: to_wire_ts(day_start)?,
                end: to_wire_ts(day_end)?,
                local_date: date.to_string(),
                local_hour: None,
            });
        }
        if date == last_date {
            break;
        }
        date = next_date;
    }
    Ok(buckets)
}

fn build_hourly_buckets(
    start: jiff::Timestamp,
    end: jiff::Timestamp,
    tz: &TimeZone,
) -> Result<Vec<UsageBucketBoundary>, RequestError> {
    let mut buckets = Vec::new();
    let mut cursor = hour_bucket_start(start, tz)?;
    while cursor < end {
        if buckets.len() >= MAX_BUCKETS {
            return Err(too_many_buckets());
        }
        let next = next_hour_bucket(cursor, tz)?;
        let dt = tz.to_datetime(cursor);
        let local_hour =
            u8::try_from(dt.hour()).map_err(|_| invalid_time_range("local hour out of range"))?;
        buckets.push(UsageBucketBoundary {
            start: to_wire_ts(cursor)?,
            end: to_wire_ts(next)?,
            local_date: dt.date().to_string(),
            local_hour: Some(local_hour),
        });
        cursor = next;
    }
    Ok(buckets)
}

fn start_of_day(date: Date, tz: &TimeZone) -> Result<jiff::Timestamp, RequestError> {
    let dt = date.at(0, 0, 0, 0);
    let ambiguous = tz.to_ambiguous_timestamp(dt);
    let ts = match ambiguous.offset() {
        AmbiguousOffset::Unambiguous { offset } => offset.to_timestamp(dt).map_err(|_| {
            invalid_time_range("day boundary is outside the representable calendar")
        })?,
        // Repeated local midnight: the day begins at the earlier occurrence.
        AmbiguousOffset::Fold { before, .. } => before.to_timestamp(dt).map_err(|_| {
            invalid_time_range("day boundary is outside the representable calendar")
        })?,
        // Skipped local midnight (such as America/Havana jumping 00:00 -> 01:00): the day begins
        // at the transition instant itself.
        AmbiguousOffset::Gap { after, .. } => {
            let before_transition = after.to_timestamp(dt).map_err(|_| {
                invalid_time_range("day boundary is outside the representable calendar")
            })?;
            match tz.following(before_transition).next() {
                Some(next) => next.timestamp(),
                None => ambiguous.compatible().map_err(|_| {
                    invalid_time_range("day boundary is outside the representable calendar")
                })?,
            }
        }
    };
    Ok(ts)
}

fn hour_bucket_start(ts: jiff::Timestamp, tz: &TimeZone) -> Result<jiff::Timestamp, RequestError> {
    let dt = tz.to_datetime(ts);
    let offset = tz.to_offset(ts);
    let elapsed_ms = i64::from(dt.minute()) * 60_000
        + i64::from(dt.second()) * 1_000
        + i64::from(dt.subsec_nanosecond() / 1_000_000);
    if elapsed_ms == 0 {
        return Ok(ts);
    }
    let candidate_ms = ts
        .as_millisecond()
        .checked_sub(elapsed_ms)
        .ok_or_else(|| invalid_time_range("hour boundary is outside the representable calendar"))?;
    let candidate = jiff::Timestamp::from_millisecond(candidate_ms)
        .map_err(|_| invalid_time_range("hour boundary is outside the representable calendar"))?;
    let candidate_dt = tz.to_datetime(candidate);
    if candidate_dt.date() == dt.date()
        && candidate_dt.hour() == dt.hour()
        && tz.to_offset(candidate) == offset
    {
        return Ok(candidate);
    }
    // A sub-hour DST transition occurred inside this local clock hour (such as
    // Australia/Lord_Howe): the bucket begins at that transition instant.
    match tz.preceding(ts).next() {
        Some(transition) => Ok(transition.timestamp()),
        None => Ok(candidate),
    }
}

fn next_hour_bucket(
    bucket_start: jiff::Timestamp,
    tz: &TimeZone,
) -> Result<jiff::Timestamp, RequestError> {
    let dt = tz.to_datetime(bucket_start);
    let offset = tz.to_offset(bucket_start);
    let elapsed_ms = i64::from(dt.minute()) * 60_000
        + i64::from(dt.second()) * 1_000
        + i64::from(dt.subsec_nanosecond() / 1_000_000);
    let step_ms = HOUR_MS - elapsed_ms;
    let candidate_ms = bucket_start
        .as_millisecond()
        .checked_add(step_ms)
        .ok_or_else(|| invalid_time_range("hour boundary is outside the representable calendar"))?;
    let candidate = jiff::Timestamp::from_millisecond(candidate_ms)
        .map_err(|_| invalid_time_range("hour boundary is outside the representable calendar"))?;
    if let Some(transition) = tz.following(bucket_start).next()
        && transition.timestamp() < candidate
    {
        let at_transition = tz.to_datetime(transition.timestamp());
        if at_transition.date() != dt.date()
            || at_transition.hour() != dt.hour()
            || tz.to_offset(transition.timestamp()) != offset
        {
            return Ok(transition.timestamp());
        }
    }
    Ok(candidate)
}

fn to_jiff_ts(ts: Timestamp) -> Result<jiff::Timestamp, RequestError> {
    jiff::Timestamp::from_millisecond(ts.unix_millis())
        .map_err(|_| invalid_time_range("timestamp is outside the representable calendar"))
}

fn to_wire_ts(ts: jiff::Timestamp) -> Result<Timestamp, RequestError> {
    Timestamp::from_unix_millis(ts.as_millisecond())
        .ok_or_else(|| invalid_time_range("bucket boundary is outside the wire timestamp range"))
}

fn invalid_time_range(message: impl Into<String>) -> RequestError {
    RequestError {
        code: ErrorCode::InvalidTimeRange,
        message: message.into(),
    }
}

fn too_many_buckets() -> RequestError {
    invalid_time_range(format!(
        "requested time window exceeds the maximum of {MAX_BUCKETS} buckets"
    ))
}
