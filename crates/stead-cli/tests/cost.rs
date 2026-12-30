//! Golden tests for `pages::cost`: several Environments' `usage_report`s in, one out.

use serde_json::{Value, json};
use stead_cli::app::pages::cost::merge;
use stead_protocol::usage_report::UsageReport;

fn report(value: Value) -> UsageReport {
    serde_json::from_value(value).unwrap()
}

fn bucket(day: u8) -> Value {
    json!({
        "start": format!("2026-12-{day:02}T05:00:00.000Z"),
        "end": format!("2026-12-{:02}T05:00:00.000Z", day + 1),
        "local_date": format!("2026-12-{day:02}"),
    })
}

fn point(tokens: u64, cost_nanos: u64) -> Value {
    json!({ "tokens": tokens, "cost_nanos": cost_nanos })
}

fn total(turns: u64, tokens: u64, cost_nanos: u64) -> Value {
    json!({ "turns": turns, "tokens": tokens, "cost_nanos": cost_nanos })
}

/// `total` with its keys.
fn keyed(keys: Value, turns: u64, tokens: u64, cost_nanos: u64) -> Value {
    let mut total = total(turns, tokens, cost_nanos);
    let total_fields = total.as_object_mut().unwrap();
    total_fields.extend(keys.as_object().unwrap().clone());
    total
}

fn by_type(input: u64, cache_read: u64, cache_write: u64, output: u64) -> Value {
    json!({
        "input": input,
        "cache_read": cache_read,
        "cache_write": cache_write,
        "output": output,
    })
}

fn cost_by_type(input: u64, read: u64, write: u64, output: u64, unsplit: u64) -> Value {
    json!({
        "input_nanos": input,
        "cache_read_nanos": read,
        "cache_write_nanos": write,
        "output_nanos": output,
        "unsplit_nanos": unsplit,
    })
}

/// A Mac's: Claude on the 22nd and 23rd, and Pi on the 23rd.
fn a_mac() -> UsageReport {
    report(json!({
        "buckets": [bucket(22), bucket(23)],
        "series": [
            { "harness": "claude", "points": [point(100, 10), point(200, 20)] },
            { "harness": "pi", "points": [point(0, 0), point(50, 5)] },
        ],
        "totals": total(4, 350, 35),
        "tokens_by_type": by_type(100, 150, 60, 40),
        "cost_by_type": cost_by_type(8, 7, 6, 9, 5),
        "by_harness": [
            keyed(json!({ "harness": "claude" }), 3, 300, 30),
            keyed(json!({ "harness": "pi" }), 1, 50, 5),
        ],
        "by_model": [
            keyed(json!({ "model": "opus", "harness": "claude" }), 3, 300, 30),
            keyed(json!({ "model": "opus", "harness": "pi" }), 1, 50, 5),
        ],
        "by_day": [
            keyed(json!({ "day": "2026-12-22" }), 1, 100, 10),
            keyed(json!({ "day": "2026-12-23" }), 3, 250, 25),
        ],
        "cache_savings_nanos": 12,
        "unpriced_turns": 1,
    }))
}

/// A server's: Agy and Claude on the 23rd and 24th.
fn a_server() -> UsageReport {
    report(json!({
        "buckets": [bucket(23), bucket(24)],
        "series": [
            { "harness": "agy", "points": [point(7, 1), point(0, 0)] },
            { "harness": "claude", "points": [point(1000, 100), point(2000, 200)] },
        ],
        "totals": total(3, 3007, 301),
        "tokens_by_type": by_type(1000, 1500, 300, 207),
        "cost_by_type": cost_by_type(100, 50, 40, 110, 1),
        "by_harness": [
            keyed(json!({ "harness": "agy" }), 1, 7, 1),
            keyed(json!({ "harness": "claude" }), 2, 3000, 300),
        ],
        "by_model": [
            keyed(json!({ "model": "gemini", "harness": "agy" }), 1, 7, 1),
            keyed(json!({ "model": "opus", "harness": "claude" }), 2, 3000, 300),
        ],
        "by_day": [
            keyed(json!({ "day": "2026-12-23" }), 2, 1007, 101),
            keyed(json!({ "day": "2026-12-24" }), 1, 2000, 200),
        ],
        "cache_savings_nanos": 30,
        "unpriced_turns": 2,
    }))
}

#[test]
fn several_environments_reports_add_up_to_one() {
    let expected = report(json!({
        "buckets": [bucket(22), bucket(23), bucket(24)],
        "series": [
            { "harness": "agy", "points": [point(0, 0), point(7, 1), point(0, 0)] },
            { "harness": "claude", "points": [point(100, 10), point(1200, 120), point(2000, 200)] },
            { "harness": "pi", "points": [point(0, 0), point(50, 5), point(0, 0)] },
        ],
        "totals": total(7, 3357, 336),
        "tokens_by_type": by_type(1100, 1650, 360, 247),
        "cost_by_type": cost_by_type(108, 57, 46, 119, 6),
        "by_harness": [
            keyed(json!({ "harness": "agy" }), 1, 7, 1),
            keyed(json!({ "harness": "claude" }), 5, 3300, 330),
            keyed(json!({ "harness": "pi" }), 1, 50, 5),
        ],
        "by_model": [
            keyed(json!({ "model": "gemini", "harness": "agy" }), 1, 7, 1),
            keyed(json!({ "model": "opus", "harness": "claude" }), 5, 3300, 330),
            keyed(json!({ "model": "opus", "harness": "pi" }), 1, 50, 5),
        ],
        "by_day": [
            keyed(json!({ "day": "2026-12-22" }), 1, 100, 10),
            keyed(json!({ "day": "2026-12-23" }), 5, 1257, 126),
            keyed(json!({ "day": "2026-12-24" }), 1, 2000, 200),
        ],
        "cache_savings_nanos": 42,
        "unpriced_turns": 3,
    }));
    assert_eq!(merge([&a_mac(), &a_server()]), expected);
    // The order they answer in doesn't matter.
    assert_eq!(merge([&a_server(), &a_mac()]), expected);
}

#[test]
fn one_environments_report_stays_as_it_is_and_none_is_empty() {
    assert_eq!(merge([&a_mac()]), a_mac());
    assert_eq!(merge([]), UsageReport::default());
}

#[test]
fn sums_that_would_overflow_stay_at_the_top() {
    let huge = report(json!({
        "buckets": [], "series": [], "totals": total(1, u64::MAX, u64::MAX),
        "tokens_by_type": by_type(u64::MAX, 0, 0, 0),
        "cost_by_type": cost_by_type(0, 0, 0, 0, u64::MAX),
        "by_harness": [], "by_model": [], "by_day": [],
        "cache_savings_nanos": u64::MAX, "unpriced_turns": 0,
    }));
    let merged = merge([&huge, &huge]);
    assert_eq!(merged.totals.cost_nanos, u64::MAX);
    assert_eq!(merged.tokens_by_type.input, u64::MAX);
    assert_eq!(merged.cost_by_type.unsplit_nanos, u64::MAX);
    assert_eq!(merged.cache_savings_nanos, u64::MAX);
}
