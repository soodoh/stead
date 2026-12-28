//! Golden JSON for `quota` Environment index records.

use serde_json::json;
use stead_protocol::Timestamp;
use stead_protocol::quota::{QUOTA_RECORD_KIND, QuotaRecord, QuotaSource, QuotaWindow};

#[test]
fn quota_record_kind_matches_wire_contract() {
    assert_eq!(QUOTA_RECORD_KIND, "quota");
}

#[test]
fn quota_record_round_trips_all_sources_and_windows() {
    let updated_at: Timestamp = "2026-12-28T12:00:00.000Z".parse().unwrap();
    let resets_at: Timestamp = "2026-12-28T17:00:00.000Z".parse().unwrap();

    let record = QuotaRecord {
        account: "work".to_owned(),
        windows: vec![
            QuotaWindow {
                name: "5h".to_owned(),
                used: 42.5,
                limit: 100.0,
                resets_at: Some(resets_at),
            },
            QuotaWindow {
                name: "monthly".to_owned(),
                used: 18.0,
                limit: 50.0,
                resets_at: None,
            },
        ],
        source: QuotaSource::Http {
            id: "proxy".to_owned(),
        },
        updated_at,
        stale_after_secs: 600,
        stale: false,
        profiles: vec!["claude".to_owned(), "claude-work".to_owned()],
    };
    let golden = json!({
        "account": "work",
        "windows": [
            {
                "name": "5h",
                "used": 42.5,
                "limit": 100.0,
                "resets_at": "2026-12-28T17:00:00.000Z",
            },
            {
                "name": "monthly",
                "used": 18.0,
                "limit": 50.0,
            },
        ],
        "source": { "type": "http", "id": "proxy" },
        "updated_at": "2026-12-28T12:00:00.000Z",
        "stale_after_secs": 600,
        "stale": false,
        "profiles": ["claude", "claude-work"],
    });
    assert_eq!(serde_json::to_value(&record).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<QuotaRecord>(golden).unwrap(),
        record
    );

    for (source, source_golden) in [
        (
            QuotaSource::Harness {
                harness: "claude".to_owned(),
            },
            json!({ "type": "harness", "harness": "claude" }),
        ),
        (QuotaSource::AgyUsage, json!({ "type": "agy_usage" })),
        (
            QuotaSource::Http {
                id: "acme".to_owned(),
            },
            json!({ "type": "http", "id": "acme" }),
        ),
    ] {
        assert_eq!(serde_json::to_value(&source).unwrap(), source_golden);
        assert_eq!(
            serde_json::from_value::<QuotaSource>(source_golden).unwrap(),
            source
        );
    }
}
