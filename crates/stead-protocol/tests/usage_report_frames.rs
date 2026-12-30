//! Golden JSON for `usage_report` requests, responses, and typed errors.

use serde_json::{Value, json};
use stead_protocol::ControlFrame;
use stead_protocol::request::{
    ErrorCode, Outcome, Request, RequestBody, RequestError, Response, ResponseBody,
};
use stead_protocol::usage_report::{
    UsageBucket, UsageBucketBoundary, UsageBucketPoint, UsageCostByType, UsageDayTotal,
    UsageHarnessSeries, UsageHarnessTotal, UsageModelTotal, UsageReport, UsageReportRequest,
    UsageTokensByType, UsageTotals,
};

fn assert_golden(frame: ControlFrame, golden: Value) {
    assert_eq!(serde_json::to_value(&frame).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ControlFrame>(golden).unwrap(),
        frame
    );
}

#[test]
fn usage_report_request_round_trips_with_and_without_filters() {
    let start = "2026-03-08T05:00:00.000Z".parse().unwrap();
    let end = "2026-03-09T04:00:00.000Z".parse().unwrap();

    let unfiltered = RequestBody::UsageReport(Box::new(UsageReportRequest {
        start,
        end,
        bucket: UsageBucket::Hour,
        time_zone: "America/New_York".to_owned(),
        harnesses: Vec::new(),
        profiles: Vec::new(),
        models: Vec::new(),
    }));
    assert!(!unfiltered.mutates());
    assert_golden(
        ControlFrame::Request(Request {
            id: 7,
            client_request_id: None,
            body: unfiltered,
        }),
        json!({
            "type": "request",
            "id": 7,
            "body": {
                "type": "usage_report",
                "start": "2026-03-08T05:00:00.000Z",
                "end": "2026-03-09T04:00:00.000Z",
                "bucket": "hour",
                "time_zone": "America/New_York",
            },
        }),
    );

    let filtered = RequestBody::UsageReport(Box::new(UsageReportRequest {
        start,
        end,
        bucket: UsageBucket::Day,
        time_zone: "UTC".to_owned(),
        harnesses: vec!["claude".to_owned(), "pi".to_owned()],
        profiles: vec!["work".to_owned()],
        models: vec!["claude-opus-4-6".to_owned()],
    }));
    assert!(!filtered.mutates());
    assert_golden(
        ControlFrame::Request(Request {
            id: 8,
            client_request_id: None,
            body: filtered,
        }),
        json!({
            "type": "request",
            "id": 8,
            "body": {
                "type": "usage_report",
                "start": "2026-03-08T05:00:00.000Z",
                "end": "2026-03-09T04:00:00.000Z",
                "bucket": "day",
                "time_zone": "UTC",
                "harnesses": ["claude", "pi"],
                "profiles": ["work"],
                "models": ["claude-opus-4-6"],
            },
        }),
    );
}

#[test]
fn usage_report_response_round_trips_every_section() {
    let report = UsageReport {
        buckets: vec![
            UsageBucketBoundary {
                start: "2026-03-08T05:00:00.000Z".parse().unwrap(),
                end: "2026-03-08T06:00:00.000Z".parse().unwrap(),
                local_date: "2026-03-08".to_owned(),
                local_hour: Some(0),
            },
            UsageBucketBoundary {
                start: "2026-03-08T06:00:00.000Z".parse().unwrap(),
                end: "2026-03-08T07:00:00.000Z".parse().unwrap(),
                local_date: "2026-03-08".to_owned(),
                local_hour: Some(1),
            },
        ],
        series: vec![UsageHarnessSeries {
            harness: "claude".to_owned(),
            points: vec![
                UsageBucketPoint {
                    tokens: 4_105,
                    cost_nanos: 12_500_000,
                },
                UsageBucketPoint::default(),
            ],
        }],
        totals: UsageTotals {
            turns: 2,
            tokens: 4_105,
            cost_nanos: 12_500_000,
        },
        tokens_by_type: UsageTokensByType {
            input: 120,
            cache_read: 3_400,
            cache_write: 500,
            output: 85,
        },
        cost_by_type: UsageCostByType {
            input_nanos: 1_000_000,
            cache_read_nanos: 2_500_000,
            cache_write_nanos: 4_000_000,
            output_nanos: 3_000_000,
            unsplit_nanos: 2_000_000,
        },
        by_harness: vec![UsageHarnessTotal {
            harness: "claude".to_owned(),
            turns: 2,
            tokens: 4_105,
            cost_nanos: 12_500_000,
        }],
        by_model: vec![UsageModelTotal {
            model: "claude-sonnet-4-6".to_owned(),
            harness: "claude".to_owned(),
            turns: 2,
            tokens: 4_105,
            cost_nanos: 12_500_000,
        }],
        by_day: vec![UsageDayTotal {
            day: "2026-03-08".to_owned(),
            turns: 2,
            tokens: 4_105,
            cost_nanos: 12_500_000,
        }],
        cache_savings_nanos: 9_180_000,
        unpriced_turns: 1,
    };

    assert_golden(
        ControlFrame::Response(Response {
            id: 7,
            outcome: Outcome::Result(ResponseBody::UsageReport {
                report: Box::new(report),
            }),
        }),
        json!({
            "type": "response",
            "id": 7,
            "result": {
                "type": "usage_report",
                "report": {
                    "buckets": [
                        {
                            "start": "2026-03-08T05:00:00.000Z",
                            "end": "2026-03-08T06:00:00.000Z",
                            "local_date": "2026-03-08",
                            "local_hour": 0,
                        },
                        {
                            "start": "2026-03-08T06:00:00.000Z",
                            "end": "2026-03-08T07:00:00.000Z",
                            "local_date": "2026-03-08",
                            "local_hour": 1,
                        },
                    ],
                    "series": [
                        {
                            "harness": "claude",
                            "points": [
                                { "tokens": 4_105, "cost_nanos": 12_500_000 },
                                { "tokens": 0, "cost_nanos": 0 },
                            ],
                        },
                    ],
                    "totals": {
                        "turns": 2,
                        "tokens": 4_105,
                        "cost_nanos": 12_500_000,
                    },
                    "tokens_by_type": {
                        "input": 120,
                        "cache_read": 3_400,
                        "cache_write": 500,
                        "output": 85,
                    },
                    "cost_by_type": {
                        "input_nanos": 1_000_000,
                        "cache_read_nanos": 2_500_000,
                        "cache_write_nanos": 4_000_000,
                        "output_nanos": 3_000_000,
                        "unsplit_nanos": 2_000_000,
                    },
                    "by_harness": [
                        {
                            "harness": "claude",
                            "turns": 2,
                            "tokens": 4_105,
                            "cost_nanos": 12_500_000,
                        },
                    ],
                    "by_model": [
                        {
                            "model": "claude-sonnet-4-6",
                            "harness": "claude",
                            "turns": 2,
                            "tokens": 4_105,
                            "cost_nanos": 12_500_000,
                        },
                    ],
                    "by_day": [
                        {
                            "day": "2026-03-08",
                            "turns": 2,
                            "tokens": 4_105,
                            "cost_nanos": 12_500_000,
                        },
                    ],
                    "cache_savings_nanos": 9_180_000,
                    "unpriced_turns": 1,
                },
            },
        }),
    );

    // Daily buckets omit `local_hour`.
    let daily_bucket = UsageBucketBoundary {
        start: "2026-03-08T05:00:00.000Z".parse().unwrap(),
        end: "2026-03-09T04:00:00.000Z".parse().unwrap(),
        local_date: "2026-03-08".to_owned(),
        local_hour: None,
    };
    assert_eq!(
        serde_json::to_value(&daily_bucket).unwrap(),
        json!({
            "start": "2026-03-08T05:00:00.000Z",
            "end": "2026-03-09T04:00:00.000Z",
            "local_date": "2026-03-08",
        })
    );
}

#[test]
fn usage_report_errors_encode_with_snake_case_codes() {
    for (code, wire) in [
        (ErrorCode::InvalidTimeZone, "invalid_time_zone"),
        (ErrorCode::InvalidTimeRange, "invalid_time_range"),
    ] {
        assert_golden(
            ControlFrame::Response(Response {
                id: 9,
                outcome: Outcome::Error(RequestError {
                    code,
                    message: "bad input".to_owned(),
                }),
            }),
            json!({
                "type": "response",
                "id": 9,
                "error": { "code": wire, "message": "bad input" },
            }),
        );
    }
}
