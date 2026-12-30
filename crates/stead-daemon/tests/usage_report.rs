//! Golden tests for `usage_report`'s pure aggregation core and end-to-end Steady tests.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::claude::{FakeClaude, Follower, on_profile};
use common::pi::FakePi;
use common::{Home, outcome};
use stead_client::Client;
use stead_daemon::database::turn_usage::TurnUsageRow;
use stead_daemon::prices::ModelPrice;
use stead_daemon::serve::Options;
use stead_daemon::session::SteadyRequests;
use stead_daemon::usage_report::aggregate;
use stead_fake_harness::{Action, Scenario, TurnSpec, TurnUsageSpec};
use stead_protocol::Timestamp;
use stead_protocol::request::{ErrorCode, Outcome, RequestBody, ResponseBody};
use stead_protocol::thread_log::ThreadId;
use stead_protocol::usage_report::{
    UsageBucket, UsageBucketBoundary, UsageBucketPoint, UsageCostByType, UsageDayTotal,
    UsageHarnessSeries, UsageHarnessTotal, UsageModelTotal, UsageReport, UsageReportRequest,
    UsageTokensByType, UsageTotals,
};

fn ts(rfc3339: &str) -> Timestamp {
    rfc3339.parse().unwrap()
}

fn row(
    ended_at: &str,
    harness: &str,
    profile: &str,
    model: &str,
    tokens: [u64; 4],
    cost_nanos: Option<u64>,
) -> TurnUsageRow {
    TurnUsageRow {
        thread_id: ThreadId::new("01KCRT0000THREAD0000000001"),
        turn_id: format!("turn-{ended_at}-{harness}-{model}"),
        ended_at: ts(ended_at),
        harness: harness.to_owned(),
        profile: profile.to_owned(),
        billing_account: format!("{harness}:default"),
        model: model.to_owned(),
        speed: String::new(),
        input_tokens: tokens[0],
        cache_read_tokens: tokens[1],
        cache_write_tokens: tokens[2],
        output_tokens: tokens[3],
        cost_nanos,
        cost_currency: cost_nanos.map(|_| "USD".to_owned()),
    }
}

fn test_prices(model: &str) -> Option<ModelPrice> {
    match model {
        // $3/M input, $0.30/M cache read, $3.75/M cache write, $15/M output
        "claude-sonnet" => Some(ModelPrice {
            input: 3e-6,
            cache_read: Some(3e-7),
            cache_write: Some(3.75e-6),
            output: 1.5e-5,
        }),
        // $2.50/M input, $1.25/M cache read, no cache_write rate, $10/M output
        "gpt-standard" => Some(ModelPrice {
            input: 2.5e-6,
            cache_read: Some(1.25e-6),
            cache_write: None,
            output: 1e-5,
        }),
        // $2/M input, explicitly free cache read (0.0), no cache_write, $8/M output
        "free-cache" => Some(ModelPrice {
            input: 2e-6,
            cache_read: Some(0.0),
            cache_write: None,
            output: 8e-6,
        }),
        // $2/M input, unpublished cache_read (None), no cache_write, $8/M output
        "no-cache-rate" => Some(ModelPrice {
            input: 2e-6,
            cache_read: None,
            cache_write: None,
            output: 8e-6,
        }),
        // Cache read rate higher than input (pathological: savings must clamp to 0)
        "expensive-cache" => Some(ModelPrice {
            input: 1e-6,
            cache_read: Some(2e-6),
            cache_write: None,
            output: 5e-6,
        }),
        _ => None,
    }
}

fn assert_accounting_invariants(report: &UsageReport) {
    assert_eq!(
        report.totals.tokens,
        report.tokens_by_type.input
            + report.tokens_by_type.cache_read
            + report.tokens_by_type.cache_write
            + report.tokens_by_type.output
    );
    assert_eq!(
        report.totals.cost_nanos,
        report.cost_by_type.input_nanos
            + report.cost_by_type.cache_read_nanos
            + report.cost_by_type.cache_write_nanos
            + report.cost_by_type.output_nanos
            + report.cost_by_type.unsplit_nanos
    );
    assert_eq!(
        report.totals.turns,
        report.by_harness.iter().map(|h| h.turns).sum::<u64>()
    );
    assert_eq!(
        report.totals.tokens,
        report.by_harness.iter().map(|h| h.tokens).sum::<u64>()
    );
    assert_eq!(
        report.totals.cost_nanos,
        report.by_harness.iter().map(|h| h.cost_nanos).sum::<u64>()
    );
    assert_eq!(
        report.totals.turns,
        report.by_model.iter().map(|m| m.turns).sum::<u64>()
    );
    assert_eq!(
        report.totals.tokens,
        report.by_model.iter().map(|m| m.tokens).sum::<u64>()
    );
    assert_eq!(
        report.totals.cost_nanos,
        report.by_model.iter().map(|m| m.cost_nanos).sum::<u64>()
    );
    assert_eq!(
        report.totals.turns,
        report.by_day.iter().map(|d| d.turns).sum::<u64>()
    );
    assert_eq!(
        report.totals.tokens,
        report.by_day.iter().map(|d| d.tokens).sum::<u64>()
    );
    assert_eq!(
        report.totals.cost_nanos,
        report.by_day.iter().map(|d| d.cost_nanos).sum::<u64>()
    );
    for series in &report.series {
        assert_eq!(series.points.len(), report.buckets.len());
    }
    assert_eq!(
        report.totals.tokens,
        report
            .series
            .iter()
            .flat_map(|s| &s.points)
            .map(|p| p.tokens)
            .sum::<u64>()
    );
    assert_eq!(
        report.totals.cost_nanos,
        report
            .series
            .iter()
            .flat_map(|s| &s.points)
            .map(|p| p.cost_nanos)
            .sum::<u64>()
    );
}

#[test]
fn golden_daily_buckets_across_dst_spring_forward_and_fall_back() {
    // America/New_York springs forward on 2026-03-08 (23h day: 05:00Z..04:00Z next day).
    // Row 1: 2026-03-09T03:30:00Z = 2026-03-08 23:30 EDT -> belongs to 2026-03-08.
    // Row 2: 2026-03-09T04:00:00Z = 2026-03-09 00:00 EDT -> belongs to 2026-03-09.
    // Row 3: 2026-03-10T04:00:00Z = 2026-03-10 00:00 EDT -> at exclusive `end`, excluded.
    let rows = vec![
        row(
            "2026-03-09T03:30:00.000Z",
            "claude",
            "claude",
            "claude-sonnet",
            [1_000, 0, 0, 200],
            None,
        ),
        row(
            "2026-03-09T04:00:00.000Z",
            "pi",
            "pi",
            "claude-sonnet",
            [500, 0, 0, 100],
            None,
        ),
        row(
            "2026-03-10T04:00:00.000Z",
            "claude",
            "claude",
            "claude-sonnet",
            [9_999, 0, 0, 0],
            None,
        ),
    ];

    let request = UsageReportRequest {
        start: ts("2026-03-07T05:00:00.000Z"),
        end: ts("2026-03-10T04:00:00.000Z"),
        bucket: UsageBucket::Day,
        time_zone: "America/New_York".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };

    let report = aggregate(&rows, &request, test_prices).unwrap();
    assert_accounting_invariants(&report);

    // Row 1 cost: 1000 * 3e-6 + 200 * 15e-6 = 0.003 + 0.003 = 0.006 USD = 6_000_000 nanos.
    // Row 2 cost: 500 * 3e-6 + 100 * 15e-6 = 0.0015 + 0.0015 = 0.003 USD = 3_000_000 nanos.
    assert_eq!(
        report,
        UsageReport {
            buckets: vec![
                UsageBucketBoundary {
                    start: ts("2026-03-07T05:00:00.000Z"),
                    end: ts("2026-03-08T05:00:00.000Z"),
                    local_date: "2026-03-07".to_owned(),
                    local_hour: None,
                },
                UsageBucketBoundary {
                    start: ts("2026-03-08T05:00:00.000Z"),
                    end: ts("2026-03-09T04:00:00.000Z"),
                    local_date: "2026-03-08".to_owned(),
                    local_hour: None,
                },
                UsageBucketBoundary {
                    start: ts("2026-03-09T04:00:00.000Z"),
                    end: ts("2026-03-10T04:00:00.000Z"),
                    local_date: "2026-03-09".to_owned(),
                    local_hour: None,
                },
            ],
            series: vec![
                UsageHarnessSeries {
                    harness: "claude".to_owned(),
                    points: vec![
                        UsageBucketPoint::default(),
                        UsageBucketPoint {
                            tokens: 1_200,
                            cost_nanos: 6_000_000,
                        },
                        UsageBucketPoint::default(),
                    ],
                },
                UsageHarnessSeries {
                    harness: "pi".to_owned(),
                    points: vec![
                        UsageBucketPoint::default(),
                        UsageBucketPoint::default(),
                        UsageBucketPoint {
                            tokens: 600,
                            cost_nanos: 3_000_000,
                        },
                    ],
                },
            ],
            totals: UsageTotals {
                turns: 2,
                tokens: 1_800,
                cost_nanos: 9_000_000,
            },
            tokens_by_type: UsageTokensByType {
                input: 1_500,
                cache_read: 0,
                cache_write: 0,
                output: 300,
            },
            cost_by_type: UsageCostByType {
                input_nanos: 4_500_000,
                cache_read_nanos: 0,
                cache_write_nanos: 0,
                output_nanos: 4_500_000,
                unsplit_nanos: 0,
            },
            by_harness: vec![
                UsageHarnessTotal {
                    harness: "claude".to_owned(),
                    turns: 1,
                    tokens: 1_200,
                    cost_nanos: 6_000_000,
                },
                UsageHarnessTotal {
                    harness: "pi".to_owned(),
                    turns: 1,
                    tokens: 600,
                    cost_nanos: 3_000_000,
                },
            ],
            by_model: vec![
                UsageModelTotal {
                    model: "claude-sonnet".to_owned(),
                    harness: "claude".to_owned(),
                    turns: 1,
                    tokens: 1_200,
                    cost_nanos: 6_000_000,
                },
                UsageModelTotal {
                    model: "claude-sonnet".to_owned(),
                    harness: "pi".to_owned(),
                    turns: 1,
                    tokens: 600,
                    cost_nanos: 3_000_000,
                },
            ],
            by_day: vec![
                UsageDayTotal {
                    day: "2026-03-08".to_owned(),
                    turns: 1,
                    tokens: 1_200,
                    cost_nanos: 6_000_000,
                },
                UsageDayTotal {
                    day: "2026-03-09".to_owned(),
                    turns: 1,
                    tokens: 600,
                    cost_nanos: 3_000_000,
                },
            ],
            cache_savings_nanos: 0,
            unpriced_turns: 0,
        }
    );

    // Fall-back day: 2026-11-01 in America/New_York is 25 hours (04:00Z..05:00Z next day).
    // 2026-11-02T04:30:00Z = 2026-11-01 23:30 EST -> still 2026-11-01.
    let fall_rows = vec![row(
        "2026-11-02T04:30:00.000Z",
        "claude",
        "claude",
        "claude-sonnet",
        [1_000, 0, 0, 0],
        None,
    )];
    let fall_req = UsageReportRequest {
        start: ts("2026-11-01T04:00:00.000Z"),
        end: ts("2026-11-02T05:00:00.000Z"),
        bucket: UsageBucket::Day,
        time_zone: "America/New_York".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };
    let fall_report = aggregate(&fall_rows, &fall_req, test_prices).unwrap();
    assert_accounting_invariants(&fall_report);
    assert_eq!(fall_report.buckets.len(), 1);
    assert_eq!(fall_report.buckets[0].start, ts("2026-11-01T04:00:00.000Z"));
    assert_eq!(fall_report.buckets[0].end, ts("2026-11-02T05:00:00.000Z"));
    assert_eq!(fall_report.buckets[0].local_date, "2026-11-01");
    assert_eq!(fall_report.by_day.len(), 1);
    assert_eq!(fall_report.by_day[0].day, "2026-11-01");
    assert_eq!(fall_report.by_day[0].cost_nanos, 3_000_000);
}

#[test]
fn golden_hourly_buckets_respect_dst_and_non_integer_offsets() {
    // Spring-forward day in America/New_York: 23 hourly buckets, skipping local hour 2.
    let spring_rows = vec![
        row(
            "2026-03-08T06:45:00.000Z", // 01:45 EST
            "claude",
            "claude",
            "claude-sonnet",
            [1_000, 0, 0, 0],
            None,
        ),
        row(
            "2026-03-08T07:15:00.000Z", // 03:15 EDT
            "claude",
            "claude",
            "claude-sonnet",
            [2_000, 0, 0, 0],
            None,
        ),
    ];
    let spring_req = UsageReportRequest {
        start: ts("2026-03-08T05:00:00.000Z"),
        end: ts("2026-03-09T04:00:00.000Z"),
        bucket: UsageBucket::Hour,
        time_zone: "America/New_York".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };
    let spring = aggregate(&spring_rows, &spring_req, test_prices).unwrap();
    assert_accounting_invariants(&spring);
    assert_eq!(spring.buckets.len(), 23);
    let hours: Vec<u8> = spring
        .buckets
        .iter()
        .map(|b| b.local_hour.unwrap())
        .collect();
    assert_eq!(
        hours,
        vec![
            0, 1, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23
        ]
    );
    assert_eq!(spring.series[0].points[1].tokens, 1_000); // 01:00 EST
    assert_eq!(spring.series[0].points[2].tokens, 2_000); // 03:00 EDT

    // Fall-back day in America/New_York: 25 hourly buckets, with TWO distinct local hour 1 buckets.
    let fall_rows = vec![
        row(
            "2026-11-01T05:30:00.000Z", // 01:30 EDT (first 1 AM)
            "claude",
            "claude",
            "claude-sonnet",
            [1_000, 0, 0, 0],
            None,
        ),
        row(
            "2026-11-01T06:30:00.000Z", // 01:30 EST (second 1 AM)
            "claude",
            "claude",
            "claude-sonnet",
            [4_000, 0, 0, 0],
            None,
        ),
    ];
    let fall_req = UsageReportRequest {
        start: ts("2026-11-01T04:00:00.000Z"),
        end: ts("2026-11-02T05:00:00.000Z"),
        bucket: UsageBucket::Hour,
        time_zone: "America/New_York".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };
    let fall = aggregate(&fall_rows, &fall_req, test_prices).unwrap();
    assert_accounting_invariants(&fall);
    assert_eq!(fall.buckets.len(), 25);
    assert_eq!(fall.buckets[1].local_hour, Some(1));
    assert_eq!(fall.buckets[1].start, ts("2026-11-01T05:00:00.000Z"));
    assert_eq!(fall.buckets[2].local_hour, Some(1));
    assert_eq!(fall.buckets[2].start, ts("2026-11-01T06:00:00.000Z"));
    assert_eq!(fall.series[0].points[1].tokens, 1_000);
    assert_eq!(fall.series[0].points[2].tokens, 4_000);

    // Asia/Kolkata (UTC+05:30): hourly buckets align to local :00 (:30 UTC).
    let ist_rows = vec![row(
        "2026-03-08T04:45:00.000Z", // 10:15 IST
        "claude",
        "claude",
        "claude-sonnet",
        [500, 0, 0, 0],
        None,
    )];
    let ist_req = UsageReportRequest {
        start: ts("2026-03-08T04:30:00.000Z"), // 10:00 IST
        end: ts("2026-03-08T06:30:00.000Z"),   // 12:00 IST
        bucket: UsageBucket::Hour,
        time_zone: "Asia/Kolkata".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };
    let ist = aggregate(&ist_rows, &ist_req, test_prices).unwrap();
    assert_accounting_invariants(&ist);
    assert_eq!(
        ist.buckets,
        vec![
            UsageBucketBoundary {
                start: ts("2026-03-08T04:30:00.000Z"),
                end: ts("2026-03-08T05:30:00.000Z"),
                local_date: "2026-03-08".to_owned(),
                local_hour: Some(10),
            },
            UsageBucketBoundary {
                start: ts("2026-03-08T05:30:00.000Z"),
                end: ts("2026-03-08T06:30:00.000Z"),
                local_date: "2026-03-08".to_owned(),
                local_hour: Some(11),
            },
        ]
    );
    assert_eq!(ist.series[0].points[0].tokens, 500);
    assert_eq!(ist.series[0].points[1].tokens, 0);
}

#[test]
fn golden_reported_vs_estimated_unsplit_unpriced_fast_and_cache_savings() {
    // 1. Reported cost with known model -> reported cost wins ($0.02 vs estimated $0.01) and is
    //    apportioned by the price table's ratios.
    //    Tokens: 1000 input ($0.003), 10000 cache_read ($0.003), 0 cache_write, 200 output ($0.003)
    //    Wait: pick weights [1, 1, 2, 4] -> exact integer apportionment!
    //    claude-sonnet: in=3e-6, cr=3e-7, cw=3.75e-6, out=15e-6
    //    1000 in = 0.003, 10000 cr = 0.003, 1600 cw = 0.006, 800 out = 0.012 -> est total = 0.024
    //    Ratios: 3 : 3 : 6 : 12 = 1 : 1 : 2 : 4 (sum 8).
    //    Reported cost: 40_000_000 nanos ($0.04) -> split [5_000_000, 5_000_000, 10_000_000, 20_000_000].
    //    Cache savings: 10_000 * (3e-6 - 3e-7) = 10_000 * 2.7e-6 = 0.027 USD = 27_000_000 nanos.
    let reported_known = row(
        "2026-06-01T10:00:00.000Z",
        "claude",
        "claude",
        "claude-sonnet",
        [1_000, 10_000, 1_600, 800],
        Some(40_000_000),
    );

    // 2. Reported cost with unknown model -> reported cost wins, all goes to `unsplit_nanos`,
    //    cache savings = 0.
    let reported_unknown = row(
        "2026-06-01T10:05:00.000Z",
        "claude",
        "claude",
        "mystery-model",
        [500, 1_000, 0, 100],
        Some(7_000_000),
    );

    // 3. Zero-token Turn with non-zero reported cost (like Claude `/compact`) even with a known
    //    model -> all goes to `unsplit_nanos`, never NaN or dropped.
    let reported_zero_tokens = row(
        "2026-06-01T10:06:00.000Z",
        "claude",
        "claude",
        "claude-sonnet",
        [0, 0, 0, 0],
        Some(2_000_000),
    );

    // 4. Estimated Turn (standard speed, no reported cost) on model with `cache_write: None`:
    //    gpt-standard: in=2.5e-6, cr=1.25e-6, cw=None (uses input 2.5e-6), out=10e-6.
    //    Tokens: [1_000, 2_000, 400, 200] ->
    //    in = 2_500_000, cr = 2_500_000, cw = 1_000_000, out = 2_000_000 -> total = 8_000_000.
    //    Cache savings: 2_000 * (2.5e-6 - 1.25e-6) = 2_500_000 nanos.
    let mut estimated_standard = row(
        "2026-06-01T10:10:00.000Z",
        "pi",
        "pi",
        "gpt-standard",
        [1_000, 2_000, 400, 200],
        None,
    );
    estimated_standard.speed = "standard".to_owned();

    // 5. Fast Turn WITHOUT reported cost -> NEVER estimated, counts in tokens only and in
    //    `unpriced_turns`, contributes 0 to cost and 0 to cache_savings_nanos.
    let mut fast_unpriced = row(
        "2026-06-01T10:15:00.000Z",
        "pi",
        "pi",
        "claude-sonnet",
        [2_000, 5_000, 0, 500],
        None,
    );
    fast_unpriced.speed = "fast".to_owned();

    // 6. Fast Turn WITH reported cost -> reported cost wins, apportioned by table prices,
    //    not counted as unpriced.
    //    1000 in (3e-6 -> 3e-3) + 200 out (15e-6 -> 3e-3) -> equal weights 1:1.
    //    Reported 12_000_000 nanos -> 6_000_000 in, 6_000_000 out.
    let mut fast_reported = row(
        "2026-06-01T10:20:00.000Z",
        "pi",
        "pi",
        "claude-sonnet",
        [1_000, 0, 0, 200],
        Some(12_000_000),
    );
    fast_reported.speed = "fast".to_owned();

    // 7. Unknown model WITHOUT reported cost -> unpriced (tokens only).
    let unknown_unpriced = row(
        "2026-06-01T10:25:00.000Z",
        "acp",
        "custom-acp",
        "",
        [300, 0, 0, 70],
        None,
    );

    // 8. Model with `cache_read: Some(0.0)` (explicitly free) -> 100% cache savings.
    //    free-cache: in=2e-6, cr=Some(0.0), out=8e-6.
    //    Tokens: [1_000, 3_000, 0, 0] -> cost: 2_000_000 in, 0 cr; savings: 3_000 * 2e-6 = 6_000_000.
    let free_cache = row(
        "2026-06-01T10:30:00.000Z",
        "pi",
        "pi",
        "free-cache",
        [1_000, 3_000, 0, 0],
        None,
    );

    // 9. Model with `cache_read: None` (unpublished rate) -> 0 cache savings (NOT 100%!),
    //    and cache_read tokens priced at `input` (2e-6).
    //    Tokens: [1_000, 3_000, 0, 0] -> cost: 2_000_000 in, 6_000_000 cr; savings: 0.
    let no_cache_rate = row(
        "2026-06-01T10:35:00.000Z",
        "pi",
        "pi",
        "no-cache-rate",
        [1_000, 3_000, 0, 0],
        None,
    );

    // 10. Model with `cache_read > input` -> cache savings clamps to 0.
    let expensive_cache = row(
        "2026-06-01T10:40:00.000Z",
        "pi",
        "pi",
        "expensive-cache",
        [0, 1_000, 0, 0],
        None,
    );

    let rows = vec![
        reported_known,
        reported_unknown,
        reported_zero_tokens,
        estimated_standard,
        fast_unpriced,
        fast_reported,
        unknown_unpriced,
        free_cache,
        no_cache_rate,
        expensive_cache,
    ];
    let req = UsageReportRequest {
        start: ts("2026-06-01T00:00:00.000Z"),
        end: ts("2026-06-02T00:00:00.000Z"),
        bucket: UsageBucket::Day,
        time_zone: "UTC".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };

    let report = aggregate(&rows, &req, test_prices).unwrap();
    assert_accounting_invariants(&report);

    assert_eq!(report.totals.turns, 10);
    assert_eq!(report.unpriced_turns, 2); // fast_unpriced + unknown_unpriced
    // Total tokens:
    //   input: 1000 + 500 + 0 + 1000 + 2000 + 1000 + 300 + 1000 + 1000 + 0 = 7_800
    //   cache_read: 10000 + 1000 + 0 + 2000 + 5000 + 0 + 0 + 3000 + 3000 + 1000 = 25_000
    //   cache_write: 1600 + 0 + 0 + 400 + 0 + 0 + 0 + 0 + 0 + 0 = 2_000
    //   output: 800 + 100 + 0 + 200 + 500 + 200 + 70 + 0 + 0 + 0 = 1_870
    assert_eq!(
        report.tokens_by_type,
        UsageTokensByType {
            input: 7_800,
            cache_read: 25_000,
            cache_write: 2_000,
            output: 1_870,
        }
    );
    assert_eq!(report.totals.tokens, 36_670);

    // Total cost by type:
    //   input_nanos: 5M (reported_known) + 2.5M (estimated_standard) + 6M (fast_reported)
    //                + 2M (free_cache) + 2M (no_cache_rate) = 17_500_000
    //   cache_read_nanos: 5M (reported_known) + 2.5M (estimated_standard)
    //                     + 0 (free_cache) + 6M (no_cache_rate) + 2M (expensive_cache) = 15_500_000
    //   cache_write_nanos: 10M (reported_known) + 1M (estimated_standard) = 11_000_000
    //   output_nanos: 20M (reported_known) + 2M (estimated_standard) + 6M (fast_reported) = 28_000_000
    //   unsplit_nanos: 7M (reported_unknown) + 2M (reported_zero_tokens) = 9_000_000
    //   total = 81_000_000
    assert_eq!(
        report.cost_by_type,
        UsageCostByType {
            input_nanos: 17_500_000,
            cache_read_nanos: 15_500_000,
            cache_write_nanos: 11_000_000,
            output_nanos: 28_000_000,
            unsplit_nanos: 9_000_000,
        }
    );
    assert_eq!(report.totals.cost_nanos, 81_000_000);

    // Cache savings:
    //   reported_known: 27_000_000
    //   estimated_standard: 2_500_000
    //   free_cache: 6_000_000
    //   no_cache_rate: 0
    //   expensive_cache: 0
    //   fast_unpriced: 0
    assert_eq!(report.cache_savings_nanos, 35_500_000);
}

#[test]
fn filters_narrow_by_harness_profile_and_model_and_reject_bad_inputs() {
    let rows = vec![
        row(
            "2026-06-01T10:00:00.000Z",
            "claude",
            "personal",
            "claude-sonnet",
            [1_000, 0, 0, 0],
            None,
        ),
        row(
            "2026-06-01T11:00:00.000Z",
            "claude",
            "work",
            "gpt-standard",
            [2_000, 0, 0, 0],
            None,
        ),
        row(
            "2026-06-01T12:00:00.000Z",
            "pi",
            "work",
            "claude-sonnet",
            [4_000, 0, 0, 0],
            None,
        ),
    ];
    let base = || UsageReportRequest {
        start: ts("2026-06-01T00:00:00.000Z"),
        end: ts("2026-06-02T00:00:00.000Z"),
        bucket: UsageBucket::Day,
        time_zone: "UTC".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };

    // Harness filter
    let by_harness = aggregate(
        &rows,
        &UsageReportRequest {
            harnesses: vec!["claude".to_owned()],
            ..base()
        },
        test_prices,
    )
    .unwrap();
    assert_eq!(by_harness.totals.turns, 2);
    assert_eq!(by_harness.totals.tokens, 3_000);

    // Profile filter
    let by_profile = aggregate(
        &rows,
        &UsageReportRequest {
            profiles: vec!["work".to_owned()],
            ..base()
        },
        test_prices,
    )
    .unwrap();
    assert_eq!(by_profile.totals.turns, 2);
    assert_eq!(by_profile.totals.tokens, 6_000);

    // Model filter
    let by_model = aggregate(
        &rows,
        &UsageReportRequest {
            models: vec!["claude-sonnet".to_owned()],
            ..base()
        },
        test_prices,
    )
    .unwrap();
    assert_eq!(by_model.totals.turns, 2);
    assert_eq!(by_model.totals.tokens, 5_000);

    // Combined AND across harness + profile + model
    let combined = aggregate(
        &rows,
        &UsageReportRequest {
            harnesses: vec!["pi".to_owned()],
            profiles: vec!["work".to_owned()],
            models: vec!["claude-sonnet".to_owned()],
            ..base()
        },
        test_prices,
    )
    .unwrap();
    assert_eq!(combined.totals.turns, 1);
    assert_eq!(combined.totals.tokens, 4_000);

    // Empty range (start == end) returns an empty report.
    let empty = aggregate(
        &rows,
        &UsageReportRequest {
            start: ts("2026-06-01T10:00:00.000Z"),
            end: ts("2026-06-01T10:00:00.000Z"),
            ..base()
        },
        test_prices,
    )
    .unwrap();
    assert_eq!(empty, UsageReport::default());

    // Invalid time zone
    let bad_tz = aggregate(
        &rows,
        &UsageReportRequest {
            time_zone: "Mars/Olympus".to_owned(),
            ..base()
        },
        test_prices,
    )
    .unwrap_err();
    assert_eq!(bad_tz.code, ErrorCode::InvalidTimeZone);

    // end < start
    let bad_range = aggregate(
        &rows,
        &UsageReportRequest {
            start: ts("2026-06-02T00:00:00.000Z"),
            end: ts("2026-06-01T00:00:00.000Z"),
            ..base()
        },
        test_prices,
    )
    .unwrap_err();
    assert_eq!(bad_range.code, ErrorCode::InvalidTimeRange);

    // Window exceeding MAX_BUCKETS fails cleanly without allocating unbounded buckets.
    let huge_range = aggregate(
        &rows,
        &UsageReportRequest {
            start: ts("2000-01-01T00:00:00.000Z"),
            end: ts("2026-01-01T00:00:00.000Z"),
            bucket: UsageBucket::Hour,
            ..base()
        },
        test_prices,
    )
    .unwrap_err();
    assert_eq!(huge_range.code, ErrorCode::InvalidTimeRange);
}

#[test]
fn golden_apportionment_rounding_zero_reported_non_usd_mixed_speed_and_partial_windows() {
    // 1. Largest-remainder apportionment preserves exact sum when reported cost doesn't divide evenly.
    //    claude-sonnet: 1000 in (3e-3), 10000 cr (3e-3), 200 out (3e-3) -> equal weights 1:1:1, cw=0.
    //    Reported 10 nanos -> [4, 3, 0, 3], sum == 10, zero-weight cache_write stays 0.
    let uneven_reported = row(
        "2026-06-01T10:15:00.000Z",
        "claude",
        "claude",
        "claude-sonnet",
        [1_000, 10_000, 0, 200],
        Some(10),
    );

    // 2. Explicit $0.00 USD reported cost wins over price table and is NOT unpriced.
    let zero_usd_reported = row(
        "2026-06-01T10:20:00.000Z",
        "claude",
        "claude",
        "claude-sonnet",
        [1_000, 0, 0, 100],
        Some(0),
    );

    // 3. Non-USD reported cost (EUR) is never added to USD totals; falls back to USD price table
    //    for standard/unknown speed (1000 in * 3e-6 = 3_000_000 nanos).
    let mut eur_row = row(
        "2026-06-01T10:25:00.000Z",
        "acp",
        "acp",
        "claude-sonnet",
        [1_000, 0, 0, 0],
        Some(99_000_000),
    );
    eur_row.cost_currency = Some("EUR".to_owned());

    // 4. `mixed` speed (pi) without reported cost is treated as non-standard -> unpriced.
    let mut mixed_speed = row(
        "2026-06-01T10:30:00.000Z",
        "pi",
        "pi",
        "claude-sonnet",
        [500, 1_000, 0, 100],
        None,
    );
    mixed_speed.speed = "mixed".to_owned();

    // 5. Row inside first hourly bucket (10:00..11:00) but strictly before `start` (10:10) -> excluded.
    let before_start = row(
        "2026-06-01T10:05:00.000Z",
        "claude",
        "claude",
        "claude-sonnet",
        [9_000, 0, 0, 0],
        Some(9_000_000),
    );

    // 6. Row inside last hourly bucket (11:00..12:00) at or after `end` (11:30) -> excluded.
    let at_end = row(
        "2026-06-01T11:30:00.000Z",
        "claude",
        "claude",
        "claude-sonnet",
        [9_000, 0, 0, 0],
        Some(9_000_000),
    );

    let req = UsageReportRequest {
        start: ts("2026-06-01T10:10:00.000Z"),
        end: ts("2026-06-01T11:30:00.000Z"),
        bucket: UsageBucket::Hour,
        time_zone: "UTC".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };
    let report = aggregate(
        &[
            before_start,
            uneven_reported,
            zero_usd_reported,
            eur_row,
            mixed_speed,
            at_end,
        ],
        &req,
        test_prices,
    )
    .unwrap();
    assert_accounting_invariants(&report);
    assert_eq!(report.buckets.len(), 2);
    assert_eq!(report.totals.turns, 4);
    assert_eq!(report.unpriced_turns, 1); // only mixed_speed
    assert_eq!(report.totals.cost_nanos, 3_000_010);
    assert_eq!(
        report.cost_by_type,
        UsageCostByType {
            input_nanos: 3_000_004,
            cache_read_nanos: 3,
            cache_write_nanos: 0,
            output_nanos: 3,
            unsplit_nanos: 0,
        }
    );
    // Cache savings: uneven_reported (10_000 * 2.7e-6 = 27_000_000), mixed_speed is unpriced -> 0.
    assert_eq!(report.cache_savings_nanos, 27_000_000);
}

#[test]
fn golden_hourly_report_spanning_local_midnight_populates_by_day_and_subhour_dst() {
    // Past-24h style hourly window in America/New_York crossing midnight from 2026-06-01 to 2026-06-02.
    // 2026-06-02T03:30Z = 2026-06-01 23:30 EDT; 2026-06-02T04:30Z = 2026-06-02 00:30 EDT.
    let rows = vec![
        row(
            "2026-06-02T03:30:00.000Z",
            "claude",
            "claude",
            "claude-sonnet",
            [1_000, 0, 0, 0],
            None,
        ),
        row(
            "2026-06-02T04:30:00.000Z",
            "claude",
            "claude",
            "claude-sonnet",
            [2_000, 0, 0, 0],
            None,
        ),
    ];
    let req = UsageReportRequest {
        start: ts("2026-06-02T03:00:00.000Z"),
        end: ts("2026-06-02T05:00:00.000Z"),
        bucket: UsageBucket::Hour,
        time_zone: "America/New_York".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };
    let report = aggregate(&rows, &req, test_prices).unwrap();
    assert_accounting_invariants(&report);
    assert_eq!(report.buckets.len(), 2);
    assert_eq!(report.buckets[0].local_date, "2026-06-01");
    assert_eq!(report.buckets[0].local_hour, Some(23));
    assert_eq!(report.buckets[1].local_date, "2026-06-02");
    assert_eq!(report.buckets[1].local_hour, Some(0));
    assert_eq!(
        report.by_day,
        vec![
            UsageDayTotal {
                day: "2026-06-01".to_owned(),
                turns: 1,
                tokens: 1_000,
                cost_nanos: 3_000_000,
            },
            UsageDayTotal {
                day: "2026-06-02".to_owned(),
                turns: 1,
                tokens: 2_000,
                cost_nanos: 6_000_000,
            },
        ]
    );

    // Midnight-skipping DST (America/Havana: 2026-03-08 00:00 jumps to 01:00 EDT = 05:00Z).
    let havana_req = UsageReportRequest {
        start: ts("2026-03-07T05:00:00.000Z"),
        end: ts("2026-03-09T04:00:00.000Z"),
        bucket: UsageBucket::Day,
        time_zone: "America/Havana".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };
    let havana = aggregate(&[], &havana_req, test_prices).unwrap();
    assert_eq!(
        havana.buckets,
        vec![
            UsageBucketBoundary {
                start: ts("2026-03-07T05:00:00.000Z"),
                end: ts("2026-03-08T05:00:00.000Z"),
                local_date: "2026-03-07".to_owned(),
                local_hour: None,
            },
            UsageBucketBoundary {
                start: ts("2026-03-08T05:00:00.000Z"),
                end: ts("2026-03-09T04:00:00.000Z"),
                local_date: "2026-03-08".to_owned(),
                local_hour: None,
            },
        ]
    );

    // 30-minute DST (Australia/Lord_Howe fall-back: 2026-04-05 02:00 +11:00 -> 01:30 +10:30 at 15:00Z).
    let lh_rows = vec![
        row(
            "2026-04-04T14:45:00.000Z", // 01:45 +11:00 (first 1 AM)
            "claude",
            "claude",
            "claude-sonnet",
            [1_000, 0, 0, 0],
            None,
        ),
        row(
            "2026-04-04T15:15:00.000Z", // 01:45 +10:30 (repeated 01:30..02:00)
            "claude",
            "claude",
            "claude-sonnet",
            [2_000, 0, 0, 0],
            None,
        ),
    ];
    let lh_req = UsageReportRequest {
        start: ts("2026-04-04T14:00:00.000Z"),
        end: ts("2026-04-04T16:30:00.000Z"),
        bucket: UsageBucket::Hour,
        time_zone: "Australia/Lord_Howe".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    };
    let lh = aggregate(&lh_rows, &lh_req, test_prices).unwrap();
    assert_accounting_invariants(&lh);
    assert_eq!(
        lh.buckets,
        vec![
            UsageBucketBoundary {
                start: ts("2026-04-04T14:00:00.000Z"),
                end: ts("2026-04-04T15:00:00.000Z"),
                local_date: "2026-04-05".to_owned(),
                local_hour: Some(1),
            },
            UsageBucketBoundary {
                start: ts("2026-04-04T15:00:00.000Z"),
                end: ts("2026-04-04T15:30:00.000Z"),
                local_date: "2026-04-05".to_owned(),
                local_hour: Some(1),
            },
            UsageBucketBoundary {
                start: ts("2026-04-04T15:30:00.000Z"),
                end: ts("2026-04-04T16:30:00.000Z"),
                local_date: "2026-04-05".to_owned(),
                local_hour: Some(2),
            },
        ]
    );
    assert_eq!(lh.series[0].points[0].tokens, 1_000);
    assert_eq!(lh.series[0].points[1].tokens, 2_000);
    assert_eq!(lh.series[0].points[2].tokens, 0);

    // Starting *exactly* at a sub-hour DST transition (01:30 +10:30 fall-back or 02:30 +11:00
    // spring-forward) must begin at that transition, never jumping back 6 months.
    let lh_at_fallback = aggregate(
        &[],
        &UsageReportRequest {
            start: ts("2026-04-04T15:00:00.000Z"),
            end: ts("2026-04-04T16:30:00.000Z"),
            bucket: UsageBucket::Hour,
            time_zone: "Australia/Lord_Howe".to_owned(),
            harnesses: Vec::new(),
            profiles: Vec::new(),
            models: Vec::new(),
        },
        test_prices,
    )
    .unwrap();
    assert_eq!(
        lh_at_fallback.buckets,
        vec![
            UsageBucketBoundary {
                start: ts("2026-04-04T15:00:00.000Z"),
                end: ts("2026-04-04T15:30:00.000Z"),
                local_date: "2026-04-05".to_owned(),
                local_hour: Some(1),
            },
            UsageBucketBoundary {
                start: ts("2026-04-04T15:30:00.000Z"),
                end: ts("2026-04-04T16:30:00.000Z"),
                local_date: "2026-04-05".to_owned(),
                local_hour: Some(2),
            },
        ]
    );

    let lh_at_spring = aggregate(
        &[],
        &UsageReportRequest {
            start: ts("2026-10-03T15:30:00.000Z"),
            end: ts("2026-10-03T17:00:00.000Z"),
            bucket: UsageBucket::Hour,
            time_zone: "Australia/Lord_Howe".to_owned(),
            harnesses: Vec::new(),
            profiles: Vec::new(),
            models: Vec::new(),
        },
        test_prices,
    )
    .unwrap();
    assert_eq!(
        lh_at_spring.buckets,
        vec![
            UsageBucketBoundary {
                start: ts("2026-10-03T15:30:00.000Z"),
                end: ts("2026-10-03T16:00:00.000Z"),
                local_date: "2026-10-04".to_owned(),
                local_hour: Some(2),
            },
            UsageBucketBoundary {
                start: ts("2026-10-03T16:00:00.000Z"),
                end: ts("2026-10-03T17:00:00.000Z"),
                local_date: "2026-10-04".to_owned(),
                local_hour: Some(3),
            },
        ]
    );

    // Historical backward-across-midnight fall-back (America/St_Johns 2006-10-29: 00:01 -02:30
    // fell back to 23:01 -03:30 on 2006-10-28 at 02:31:00Z).
    let st_johns_rows = vec![
        row(
            "2006-10-29T02:30:30.000Z",
            "claude",
            "claude",
            "claude-sonnet",
            [1_000, 0, 0, 0],
            None,
        ),
        row(
            "2006-10-29T02:45:00.000Z",
            "claude",
            "claude",
            "claude-sonnet",
            [2_000, 0, 0, 0],
            None,
        ),
    ];
    let st_johns_1 = aggregate(
        &st_johns_rows,
        &UsageReportRequest {
            start: ts("2006-10-29T02:30:30.000Z"),
            end: ts("2006-10-29T02:35:00.000Z"),
            bucket: UsageBucket::Day,
            time_zone: "America/St_Johns".to_owned(),
            harnesses: Vec::new(),
            profiles: Vec::new(),
            models: Vec::new(),
        },
        test_prices,
    )
    .unwrap();
    assert_accounting_invariants(&st_johns_1);
    assert_eq!(st_johns_1.buckets.len(), 1);
    assert_eq!(st_johns_1.totals.turns, 1);

    let st_johns_2 = aggregate(
        &st_johns_rows,
        &UsageReportRequest {
            start: ts("2006-10-29T02:45:00.000Z"),
            end: ts("2006-10-29T03:00:00.000Z"),
            bucket: UsageBucket::Day,
            time_zone: "America/St_Johns".to_owned(),
            harnesses: Vec::new(),
            profiles: Vec::new(),
            models: Vec::new(),
        },
        test_prices,
    )
    .unwrap();
    assert_accounting_invariants(&st_johns_2);
    assert_eq!(st_johns_2.buckets.len(), 1);
    assert_eq!(st_johns_2.totals.turns, 1);
}

fn steady_options(home: &Home) -> Options {
    common::disable_auto_titles(home);
    Options {
        requests: Arc::new(SteadyRequests),
        ..home.options()
    }
}

fn fetch_usage_report(client: &Client, request: UsageReportRequest) -> UsageReport {
    let req_id = client.request(RequestBody::UsageReport(Box::new(request)));
    match outcome(client, req_id) {
        Outcome::Result(ResponseBody::UsageReport { report }) => *report,
        other => panic!("expected UsageReport result, got {other:?}"),
    }
}

#[test]
fn steady_usage_report_aggregates_fake_harness_turn_usage_and_applies_filters() {
    let home = Home::new();
    let work_home = home.claude().parent().unwrap().join("work-claude");
    home.configure(&format!(
        r#"
        [titles]
        auto = false
        refine = "off"

        [profiles.work]
        harness = "claude"
        home = "{}"
        usage.account = "acme-corp"
        "#,
        work_home.display()
    ));

    // Turn 1 (claude / profile "claude" / claude-sonnet-4-6, reported $0.04 at t0 = 2023-11-14T22:13:20Z).
    // Price table for claude-sonnet-4-6: in=3e-6, cr=3e-7, cw=3.75e-6, out=15e-6.
    // Weights: 1000*3e-6=0.003, 10000*3e-7=0.003, 1600*3.75e-6=0.006, 800*15e-6=0.012 (ratios 1:1:2:4).
    // Apportioned $0.04 (40_000_000): [5_000_000, 5_000_000, 10_000_000, 20_000_000].
    // Cache savings: 10_000 * (3e-6 - 3e-7) = 27_000_000 nanos.
    let claude = FakeClaude::install(
        &home,
        &Scenario::claude().with_turn(
            TurnSpec::new()
                .with_action(Action::TurnUsage(TurnUsageSpec {
                    model: Some("claude-sonnet-4-6".to_owned()),
                    input_tokens: 1_000,
                    cache_read_tokens: 10_000,
                    cache_write_tokens: 1_600,
                    output_tokens: 800,
                    cost_usd: Some(0.04),
                    ..TurnUsageSpec::default()
                }))
                .with_action(Action::text(["Sonnet done."])),
        ),
    );

    // Turn 3 (pi / profile "pi" / gpt-4o, no reported cost -> estimated from bundled price table).
    // Price table for gpt-4o: in=2.5e-6, cr=1.25e-6, cw=None, out=1e-5.
    // Estimated: 1000*2.5e-6=2_500_000, 2000*1.25e-6=2_500_000, 200*1e-5=2_000_000 -> total 7_000_000.
    // Cache savings: 2_000 * (2.5e-6 - 1.25e-6) = 2_500_000 nanos.
    let _pi = FakePi::install(
        &home,
        &Scenario::pi().with_turn(
            TurnSpec::new()
                .with_action(Action::TurnUsage(TurnUsageSpec {
                    model: Some("gpt-4o".to_owned()),
                    input_tokens: 1_000,
                    cache_read_tokens: 2_000,
                    cache_write_tokens: 0,
                    output_tokens: 200,
                    cost_usd: None,
                    ..TurnUsageSpec::default()
                }))
                .with_action(Action::text(["Pi done."])),
        ),
    );

    let _steady = home.start(steady_options(&home));

    // t0 = 2023-11-14T22:13:20.000Z (2023-11-14 14:13:20 America/Los_Angeles)
    let claude_thread = Follower::of_a_new_thread(&home);
    claude_thread.send("First turn");
    claude_thread.wait_for_turns(1);

    // Advance 3 hours -> 2023-11-15T01:13:20.000Z (2023-11-14 17:13:20 America/Los_Angeles,
    // still Nov 14 in Los Angeles but Nov 15 in UTC).
    home.advance_clock(Duration::from_secs(3 * 3600));

    // Turn 2 (claude / profile "work" / claude-opus-4-6, reported $0.05).
    // Price table for claude-opus-4-6: in=5e-6, out=2.5e-5 -> 500*5e-6=0.0025, 100*2.5e-5=0.0025 (1:1).
    // Apportioned $0.05 (50_000_000): [25_000_000, 0, 0, 25_000_000].
    claude.script(
        &Scenario::claude().with_turn(
            TurnSpec::new()
                .with_action(Action::TurnUsage(TurnUsageSpec {
                    model: Some("claude-opus-4-6".to_owned()),
                    input_tokens: 500,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    output_tokens: 100,
                    cost_usd: Some(0.05),
                    ..TurnUsageSpec::default()
                }))
                .with_action(Action::text(["Work done."])),
        ),
    );
    let (work_client, _) = home.connect();
    let work_thread = Follower::of_a_new_thread_with(work_client, Some(on_profile("work")));
    work_thread.send("Work turn");
    work_thread.wait_for_turns(1);

    let (pi_client, _) = home.connect();
    let pi_thread = Follower::of_a_new_thread_with(pi_client, Some(on_profile("pi")));
    pi_thread.send("Pi turn");
    pi_thread.wait_for_turns(1);

    let (client, _) = home.connect();

    // Unfiltered in America/Los_Angeles: all 3 Turns fall on local day 2023-11-14.
    let la_report = fetch_usage_report(
        &client,
        UsageReportRequest {
            start: ts("2023-11-14T08:00:00.000Z"),
            end: ts("2023-11-15T08:00:00.000Z"),
            bucket: UsageBucket::Day,
            time_zone: "America/Los_Angeles".to_owned(),
            harnesses: Vec::new(),
            profiles: Vec::new(),
            models: Vec::new(),
        },
    );
    assert_accounting_invariants(&la_report);
    assert_eq!(la_report.totals.turns, 3);
    assert_eq!(la_report.unpriced_turns, 0);
    assert_eq!(la_report.totals.tokens, 13_400 + 600 + 3_200);
    assert_eq!(
        la_report.totals.cost_nanos,
        40_000_000 + 50_000_000 + 7_000_000
    );
    assert_eq!(
        la_report.cost_by_type,
        UsageCostByType {
            input_nanos: 5_000_000 + 25_000_000 + 2_500_000,
            cache_read_nanos: 5_000_000 + 2_500_000,
            cache_write_nanos: 10_000_000,
            output_nanos: 20_000_000 + 25_000_000 + 2_000_000,
            unsplit_nanos: 0,
        }
    );
    assert_eq!(la_report.cache_savings_nanos, 27_000_000 + 2_500_000);
    assert_eq!(la_report.by_day.len(), 1);
    assert_eq!(la_report.by_day[0].day, "2023-11-14");
    assert_eq!(
        la_report.by_harness,
        vec![
            UsageHarnessTotal {
                harness: "claude".to_owned(),
                turns: 2,
                tokens: 14_000,
                cost_nanos: 90_000_000,
            },
            UsageHarnessTotal {
                harness: "pi".to_owned(),
                turns: 1,
                tokens: 3_200,
                cost_nanos: 7_000_000,
            },
        ]
    );

    // Same window in UTC splits the 3 Turns across 2023-11-14 (Turn 1) and 2023-11-15 (Turns 2 & 3).
    let utc_report = fetch_usage_report(
        &client,
        UsageReportRequest {
            start: ts("2023-11-14T00:00:00.000Z"),
            end: ts("2023-11-16T00:00:00.000Z"),
            bucket: UsageBucket::Day,
            time_zone: "UTC".to_owned(),
            harnesses: Vec::new(),
            profiles: Vec::new(),
            models: Vec::new(),
        },
    );
    assert_accounting_invariants(&utc_report);
    assert_eq!(
        utc_report.by_day,
        vec![
            UsageDayTotal {
                day: "2023-11-14".to_owned(),
                turns: 1,
                tokens: 13_400,
                cost_nanos: 40_000_000,
            },
            UsageDayTotal {
                day: "2023-11-15".to_owned(),
                turns: 2,
                tokens: 3_800,
                cost_nanos: 57_000_000,
            },
        ]
    );

    // Harness filter narrows to `pi`.
    let pi_only = fetch_usage_report(
        &client,
        UsageReportRequest {
            start: ts("2023-11-14T00:00:00.000Z"),
            end: ts("2023-11-16T00:00:00.000Z"),
            bucket: UsageBucket::Day,
            time_zone: "UTC".to_owned(),
            harnesses: vec!["pi".to_owned()],
            profiles: Vec::new(),
            models: Vec::new(),
        },
    );
    assert_eq!(pi_only.totals.turns, 1);
    assert_eq!(pi_only.totals.cost_nanos, 7_000_000);
    assert_eq!(pi_only.by_harness.len(), 1);
    assert_eq!(pi_only.by_harness[0].harness, "pi");

    // Profile filter narrows to `work`.
    let work_only = fetch_usage_report(
        &client,
        UsageReportRequest {
            start: ts("2023-11-14T00:00:00.000Z"),
            end: ts("2023-11-16T00:00:00.000Z"),
            bucket: UsageBucket::Day,
            time_zone: "UTC".to_owned(),
            harnesses: Vec::new(),
            profiles: vec!["work".to_owned()],
            models: Vec::new(),
        },
    );
    assert_eq!(work_only.totals.turns, 1);
    assert_eq!(work_only.totals.cost_nanos, 50_000_000);
    assert_eq!(work_only.by_model[0].model, "claude-opus-4-6");

    // Model filter narrows to `claude-sonnet-4-6`.
    let sonnet_only = fetch_usage_report(
        &client,
        UsageReportRequest {
            start: ts("2023-11-14T00:00:00.000Z"),
            end: ts("2023-11-16T00:00:00.000Z"),
            bucket: UsageBucket::Day,
            time_zone: "UTC".to_owned(),
            harnesses: Vec::new(),
            profiles: Vec::new(),
            models: vec!["claude-sonnet-4-6".to_owned()],
        },
    );
    assert_eq!(sonnet_only.totals.turns, 1);
    assert_eq!(sonnet_only.totals.cost_nanos, 40_000_000);
}

#[test]
fn steady_usage_report_refuses_invalid_time_zone_and_time_range() {
    let home = Home::new();
    let _steady = home.start(steady_options(&home));
    let (client, _) = home.connect();

    let bad_tz_id = client.request(RequestBody::UsageReport(Box::new(UsageReportRequest {
        start: ts("2023-11-14T00:00:00.000Z"),
        end: ts("2023-11-15T00:00:00.000Z"),
        bucket: UsageBucket::Day,
        time_zone: "Not/A_Zone".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    })));
    match outcome(&client, bad_tz_id) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::InvalidTimeZone),
        other => panic!("expected InvalidTimeZone, got {other:?}"),
    }

    let bad_range_id = client.request(RequestBody::UsageReport(Box::new(UsageReportRequest {
        start: ts("2023-11-15T00:00:00.000Z"),
        end: ts("2023-11-14T00:00:00.000Z"),
        bucket: UsageBucket::Day,
        time_zone: "UTC".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    })));
    match outcome(&client, bad_range_id) {
        Outcome::Error(err) => assert_eq!(err.code, ErrorCode::InvalidTimeRange),
        other => panic!("expected InvalidTimeRange, got {other:?}"),
    }
}
