//! The arithmetic of Cost & tokens: merging the `usage_report`s of several Environments into
//! one, and splitting a whole into shares. Each Environment counts its own Turns, so the merged
//! report adds them up.

use std::collections::BTreeMap;

use stead_protocol::usage_report::{
    UsageBucketPoint, UsageDayTotal, UsageHarnessSeries, UsageHarnessTotal, UsageModelTotal,
    UsageReport, UsageTotals,
};

fn add(sum: &mut u64, more: u64) {
    *sum = sum.saturating_add(more);
}

fn add_totals(sum: &mut UsageTotals, turns: u64, tokens: u64, cost_nanos: u64) {
    add(&mut sum.turns, turns);
    add(&mut sum.tokens, tokens);
    add(&mut sum.cost_nanos, cost_nanos);
}

/// The report of all of `reports` together. Timeline buckets are matched by when they start, and
/// everything else by its keys, in the order that a single report has them.
pub fn merge<'a>(reports: impl IntoIterator<Item = &'a UsageReport>) -> UsageReport {
    let mut merged = UsageReport::default();
    let mut buckets = BTreeMap::new();
    let mut series: BTreeMap<&str, BTreeMap<_, UsageBucketPoint>> = BTreeMap::new();
    let mut harnesses: BTreeMap<&str, UsageTotals> = BTreeMap::new();
    let mut models: BTreeMap<(&str, &str), UsageTotals> = BTreeMap::new();
    let mut days: BTreeMap<&str, UsageTotals> = BTreeMap::new();

    for report in reports {
        for bucket in &report.buckets {
            buckets
                .entry(bucket.start)
                .or_insert_with(|| bucket.clone());
        }
        for one in &report.series {
            let points = series.entry(&one.harness).or_default();
            for (bucket, point) in report.buckets.iter().zip(&one.points) {
                let sum = points.entry(bucket.start).or_default();
                add(&mut sum.tokens, point.tokens);
                add(&mut sum.cost_nanos, point.cost_nanos);
            }
        }

        let totals = report.totals;
        add_totals(
            &mut merged.totals,
            totals.turns,
            totals.tokens,
            totals.cost_nanos,
        );

        let tokens = &mut merged.tokens_by_type;
        add(&mut tokens.input, report.tokens_by_type.input);
        add(&mut tokens.cache_read, report.tokens_by_type.cache_read);
        add(&mut tokens.cache_write, report.tokens_by_type.cache_write);
        add(&mut tokens.output, report.tokens_by_type.output);

        let (cost, more) = (&mut merged.cost_by_type, &report.cost_by_type);
        add(&mut cost.input_nanos, more.input_nanos);
        add(&mut cost.cache_read_nanos, more.cache_read_nanos);
        add(&mut cost.cache_write_nanos, more.cache_write_nanos);
        add(&mut cost.output_nanos, more.output_nanos);
        add(&mut cost.unsplit_nanos, more.unsplit_nanos);

        add(&mut merged.cache_savings_nanos, report.cache_savings_nanos);
        add(&mut merged.unpriced_turns, report.unpriced_turns);

        for it in &report.by_harness {
            let sum = harnesses.entry(&it.harness).or_default();
            add_totals(sum, it.turns, it.tokens, it.cost_nanos);
        }
        for it in &report.by_model {
            let sum = models.entry((&it.model, &it.harness)).or_default();
            add_totals(sum, it.turns, it.tokens, it.cost_nanos);
        }
        for it in &report.by_day {
            let sum = days.entry(&it.day).or_default();
            add_totals(sum, it.turns, it.tokens, it.cost_nanos);
        }
    }

    merged.series = series
        .into_iter()
        .map(|(harness, points)| {
            let point = |start| points.get(start).copied().unwrap_or_default();
            UsageHarnessSeries {
                harness: harness.to_owned(),
                points: buckets.keys().map(point).collect(),
            }
        })
        .collect();
    merged.buckets = buckets.into_values().collect();
    merged.by_harness = harnesses
        .into_iter()
        .map(|(harness, sum)| UsageHarnessTotal {
            harness: harness.to_owned(),
            turns: sum.turns,
            tokens: sum.tokens,
            cost_nanos: sum.cost_nanos,
        })
        .collect();
    merged.by_model = models
        .into_iter()
        .map(|((model, harness), sum)| UsageModelTotal {
            model: model.to_owned(),
            harness: harness.to_owned(),
            turns: sum.turns,
            tokens: sum.tokens,
            cost_nanos: sum.cost_nanos,
        })
        .collect();
    merged.by_day = days
        .into_iter()
        .map(|(day, sum)| UsageDayTotal {
            day: day.to_owned(),
            turns: sum.turns,
            tokens: sum.tokens,
            cost_nanos: sum.cost_nanos,
        })
        .collect();
    merged
}

/// Splits `units` in proportion to `values`, so that the parts add up to `units`: each gets its
/// whole units, and the ones with the largest remainders one more. Of nothing, all get none.
pub(crate) fn apportion(values: &[u64], units: u64) -> Vec<u64> {
    let total: u128 = values.iter().map(|it| u128::from(*it)).sum();
    if total == 0 {
        return vec![0; values.len()];
    }
    let exact = values.iter().map(|it| u128::from(*it) * u128::from(units));
    let (mut parts, remainders): (Vec<u64>, Vec<u128>) = exact
        .map(|it| (u64::try_from(it / total).unwrap_or(units), it % total))
        .unzip();
    let left = units.saturating_sub(parts.iter().sum());
    let mut largest: Vec<usize> = (0..values.len()).collect();
    largest.sort_by_key(|at| std::cmp::Reverse(remainders[*at]));
    for at in largest.into_iter().take(usize::try_from(left).unwrap_or(0)) {
        parts[at] += 1;
    }
    parts
}
