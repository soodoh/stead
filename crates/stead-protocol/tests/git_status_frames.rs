//! Golden JSON for `git_status` Environment index records and their pull request badge slot.

use serde_json::json;
use stead_protocol::git_status::{
    GIT_STATUS_RECORD_KIND, GitStatusRecord, PullRequestBadge, PullRequestState,
};

#[test]
fn git_status_record_kind_matches_wire_contract() {
    assert_eq!(GIT_STATUS_RECORD_KIND, "git_status");
}

#[test]
fn git_status_record_round_trips_full_and_minimal_shapes() {
    let full = GitStatusRecord {
        branch: Some("feature/status".to_owned()),
        dirty_count: 3,
        ahead: Some(2),
        behind: Some(1),
        pull_request: Some(PullRequestBadge {
            number: 57,
            state: PullRequestState::Open,
        }),
    };
    let golden_full = json!({
        "branch": "feature/status",
        "dirty_count": 3,
        "ahead": 2,
        "behind": 1,
        "pull_request": { "number": 57, "state": "open" },
    });
    assert_eq!(serde_json::to_value(&full).unwrap(), golden_full);
    assert_eq!(
        serde_json::from_value::<GitStatusRecord>(golden_full).unwrap(),
        full
    );

    let minimal = GitStatusRecord::default();
    let golden_minimal = json!({ "dirty_count": 0 });
    assert_eq!(serde_json::to_value(&minimal).unwrap(), golden_minimal);
    assert_eq!(
        serde_json::from_value::<GitStatusRecord>(golden_minimal).unwrap(),
        minimal
    );

    // Records written with only branch and pull_request (as older fixtures/tests do) still decode.
    let legacy = json!({
        "branch": "release",
        "pull_request": { "number": 57, "state": "draft" },
    });
    assert_eq!(
        serde_json::from_value::<GitStatusRecord>(legacy).unwrap(),
        GitStatusRecord {
            branch: Some("release".to_owned()),
            dirty_count: 0,
            ahead: None,
            behind: None,
            pull_request: Some(PullRequestBadge {
                number: 57,
                state: PullRequestState::Draft,
            }),
        }
    );
}

#[test]
fn pull_request_state_serializes_in_snake_case() {
    for (state, name) in [
        (PullRequestState::Open, "open"),
        (PullRequestState::Draft, "draft"),
        (PullRequestState::Merged, "merged"),
        (PullRequestState::Closed, "closed"),
    ] {
        assert_eq!(serde_json::to_value(state).unwrap(), json!(name));
        assert_eq!(
            serde_json::from_value::<PullRequestState>(json!(name)).unwrap(),
            state
        );
    }
}
