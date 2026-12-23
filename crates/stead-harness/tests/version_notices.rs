//! When a Harness's version, or its lack of a tested range, gets a notice.

use stead_harness::capabilities::{HarnessVersion, TestedVersionRange};
use stead_harness::event::{Event, EventKind, NoticeLevel};
use stead_harness::version_notice::{SessionVersionNotice, UntestedHarnessNotice};

fn tested(min: [u64; 3], max: [u64; 3]) -> TestedVersionRange {
    let version = |[major, minor, patch]: [u64; 3]| HarnessVersion::new(major, minor, patch);
    TestedVersionRange::bounded(version(min), version(max)).expect("a valid range")
}

fn warning(text: &str) -> Option<Event> {
    Some(Event::new(EventKind::Notice {
        level: NoticeLevel::Warning,
        text: text.to_owned(),
    }))
}

#[test]
fn a_version_outside_the_tested_range_gets_one_notice_per_session_start() {
    let range = tested([2, 1, 0], [2, 1, 50]);
    let expected = warning(
        "Claude 2.1.51 is outside the versions Stead was tested with (2.1.0 to 2.1.50). \
         It still runs, but some things may not work.",
    );

    let mut notice = SessionVersionNotice::default();
    assert_eq!(notice.check("Claude", &range, Some("2.1.51")), expected);
    assert_eq!(notice.check("Claude", &range, Some("2.1.51")), None);

    // The next process starts the session again.
    let mut next = SessionVersionNotice::default();
    assert_eq!(next.check("Claude", &range, Some("2.1.51")), expected);
}

#[test]
fn a_restored_adapter_does_not_repeat_the_notice() {
    let range = tested([1, 0, 0], [1, 0, 0]);
    let mut notice = SessionVersionNotice::default();
    assert!(notice.check("pi", &range, Some("1.1.0")).is_some());

    let saved = serde_json::to_string(&notice).unwrap();
    let mut restored: SessionVersionNotice = serde_json::from_str(&saved).unwrap();
    assert_eq!(restored.check("pi", &range, Some("1.1.0")), None);
}

#[test]
fn a_tested_version_gets_no_notice() {
    let range = tested([2, 1, 0], [2, 1, 50]);
    let mut notice = SessionVersionNotice::default();
    assert_eq!(notice.check("Claude", &range, Some("2.1.50")), None);
}

#[test]
fn the_notice_names_the_tested_versions() {
    for (range, versions) in [
        (tested([2, 1, 348], [2, 1, 348]), "2.1.348"),
        (
            TestedVersionRange::at_least(HarnessVersion::new(2, 0, 0)),
            "2.0.0 or later",
        ),
    ] {
        let expected = format!(
            "pi 1.0.0 is outside the versions Stead was tested with ({versions}). \
             It still runs, but some things may not work."
        );
        assert_eq!(
            SessionVersionNotice::default().check("pi", &range, Some("1.0.0")),
            warning(&expected)
        );
    }
}

#[test]
fn a_version_that_cannot_be_checked_gets_a_notice() {
    let range = tested([1, 0, 0], [1, 2, 0]);
    assert_eq!(
        SessionVersionNotice::default().check("pi", &range, Some("nightly")),
        warning(
            "Stead can't tell whether pi \"nightly\" is one of the versions it was tested with \
             (1.0.0 to 1.2.0). It still runs, but some things may not work."
        )
    );
    assert_eq!(
        SessionVersionNotice::default().check("pi", &range, None),
        warning(
            "pi didn't report its version. Stead was tested with 1.0.0 to 1.2.0. \
             It still runs, but some things may not work."
        )
    );
}

#[test]
fn a_harness_with_no_tested_range_gets_one_notice_per_profile() {
    let untested = TestedVersionRange::untested();
    // No version can be outside a range that doesn't exist.
    assert_eq!(
        SessionVersionNotice::default().check("Muse", &untested, Some("1.0.0")),
        None
    );

    let mut profile = UntestedHarnessNotice::default();
    assert_eq!(
        profile.check("Muse", &untested),
        warning("Stead wasn't tested with Muse. It still runs, but some things may not work.")
    );
    let saved = serde_json::to_string(&profile).unwrap();
    let mut restored: UntestedHarnessNotice = serde_json::from_str(&saved).unwrap();
    assert_eq!(restored.check("Muse", &untested), None);

    let mut other_profile = UntestedHarnessNotice::default();
    assert!(other_profile.check("Muse", &untested).is_some());
}

#[test]
fn a_harness_with_a_tested_range_gets_no_untested_notice() {
    let range = tested([1, 0, 0], [1, 2, 0]);
    assert_eq!(UntestedHarnessNotice::default().check("pi", &range), None);
}
