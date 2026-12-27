//! Golden JSON for `thread_link` and the `thread_links` Environment index record.

use serde_json::json;
use stead_protocol::forge::{
    IssueCard, IssueState, Mergeability, PullRequestCard, ReviewDecision, THREAD_LINKS_RECORD_KIND,
    ThreadLinksRecord,
};
use stead_protocol::git_status::PullRequestState;
use stead_protocol::request::{ErrorCode, RequestBody, ResponseBody};
use stead_protocol::thread_log::ThreadId;

#[test]
fn a_thread_link_is_a_mutating_request_with_a_url() {
    let request = RequestBody::ThreadLink {
        thread_id: ThreadId::new("01HF7YAT00THREAD0000000000"),
        url: "https://github.com/soodoh/stead/pull/57".to_owned(),
    };
    let golden = json!({
        "type": "thread_link",
        "thread_id": "01HF7YAT00THREAD0000000000",
        "url": "https://github.com/soodoh/stead/pull/57",
    });
    assert!(request.mutates());
    assert_eq!(serde_json::to_value(&request).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<RequestBody>(golden).unwrap(),
        request
    );
    assert_eq!(
        serde_json::to_value(ResponseBody::ThreadLinked).unwrap(),
        json!({ "type": "thread_linked" })
    );
    assert_eq!(
        serde_json::to_value(ErrorCode::InvalidLink).unwrap(),
        json!("invalid_link")
    );
}

#[test]
fn a_links_record_round_trips_full_and_not_yet_looked_up_cards() {
    assert_eq!(THREAD_LINKS_RECORD_KIND, "thread_links");
    let record = ThreadLinksRecord {
        pull_requests: vec![
            PullRequestCard {
                url: "https://github.com/soodoh/stead/pull/57".to_owned(),
                repository: "soodoh/stead".to_owned(),
                number: 57,
                owned: true,
                title: Some("feat: add a forge".to_owned()),
                state: Some(PullRequestState::Open),
                failing_checks: vec!["Lint".to_owned()],
                review_decision: Some(ReviewDecision::ChangesRequested),
                mergeability: Some(Mergeability::Conflicting),
            },
            PullRequestCard {
                url: "https://github.com/soodoh/stead/pull/58".to_owned(),
                repository: "soodoh/stead".to_owned(),
                number: 58,
                owned: false,
                title: None,
                state: None,
                failing_checks: Vec::new(),
                review_decision: None,
                mergeability: None,
            },
        ],
        issues: vec![IssueCard {
            url: "https://github.com/soodoh/stead/issues/198".to_owned(),
            repository: "soodoh/stead".to_owned(),
            number: 198,
            title: Some("GitHub forge interface".to_owned()),
            state: Some(IssueState::Closed),
        }],
    };
    let golden = json!({
        "pull_requests": [
            {
                "url": "https://github.com/soodoh/stead/pull/57",
                "repository": "soodoh/stead",
                "number": 57,
                "owned": true,
                "title": "feat: add a forge",
                "state": "open",
                "failing_checks": ["Lint"],
                "review_decision": "changes_requested",
                "mergeability": "conflicting",
            },
            {
                "url": "https://github.com/soodoh/stead/pull/58",
                "repository": "soodoh/stead",
                "number": 58,
                "owned": false,
                "failing_checks": [],
            },
        ],
        "issues": [{
            "url": "https://github.com/soodoh/stead/issues/198",
            "repository": "soodoh/stead",
            "number": 198,
            "title": "GitHub forge interface",
            "state": "closed",
        }],
    });
    assert_eq!(serde_json::to_value(&record).unwrap(), golden);
    assert_eq!(
        serde_json::from_value::<ThreadLinksRecord>(golden).unwrap(),
        record
    );
    assert_eq!(
        serde_json::from_value::<ThreadLinksRecord>(json!({})).unwrap(),
        ThreadLinksRecord::default()
    );
}
