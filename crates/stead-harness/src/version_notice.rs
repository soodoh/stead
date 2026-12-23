//! Notices about Harness versions Stead wasn't tested with. The Harness runs either way.
//!
//! - [`SessionVersionNotice`] is for a version outside the tested range. The adapter keeps it in
//!   its saved state, so each process gets at most one notice.
//! - [`UntestedHarnessNotice`] is for a Harness with no tested range at all. An adapter lives
//!   only as long as its process, so Steady keeps this one with the Harness profile.

use serde::{Deserialize, Serialize};

use crate::capabilities::{TestedVersionRange, VersionCheck};
use crate::event::{Event, EventKind, NoticeLevel};

const STILL_RUNS: &str = "It still runs, but some things may not work.";

/// Checks the Harness version once per session start.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionVersionNotice {
    checked: bool,
}

impl SessionVersionNotice {
    /// Returns the notice to emit when a session of `harness` starts, on the first call only.
    ///
    /// There is one unless the `reported` version is known to be in the `tested` range. A
    /// Harness with no tested range gets none here, because [`UntestedHarnessNotice`] covers it.
    pub fn check(
        &mut self,
        harness: &str,
        tested: &TestedVersionRange,
        reported: Option<&str>,
    ) -> Option<Event> {
        if std::mem::replace(&mut self.checked, true) {
            return None;
        }
        let TestedVersionRange::Range { min, max } = tested else {
            return None;
        };
        let versions = match max {
            Some(max) if max == min => min.to_string(),
            Some(max) => format!("{min} to {max}"),
            None => format!("{min} or later"),
        };
        let Some(reported) = reported else {
            return Some(warning(format!(
                "{harness} didn't report its version. Stead was tested with {versions}. \
                 {STILL_RUNS}"
            )));
        };
        match tested.check_str(reported) {
            VersionCheck::Tested | VersionCheck::Untested => None,
            VersionCheck::OutsideRange => Some(warning(format!(
                "{harness} {reported} is outside the versions Stead was tested with \
                 ({versions}). {STILL_RUNS}"
            ))),
            VersionCheck::Unparseable => Some(warning(format!(
                "Stead can't tell whether {harness} {reported:?} is one of the versions it was \
                 tested with ({versions}). {STILL_RUNS}"
            ))),
        }
    }
}

/// Tells the user once per Harness profile that its Harness has no tested range.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UntestedHarnessNotice {
    shown: bool,
}

impl UntestedHarnessNotice {
    /// Returns the notice to show when a session of `harness` starts under this profile, once,
    /// and only if the adapter declares no `tested` range.
    pub fn check(&mut self, harness: &str, tested: &TestedVersionRange) -> Option<Event> {
        if *tested != TestedVersionRange::Untested || std::mem::replace(&mut self.shown, true) {
            return None;
        }
        Some(warning(format!(
            "Stead wasn't tested with {harness}. {STILL_RUNS}"
        )))
    }
}

fn warning(text: String) -> Event {
    Event::new(EventKind::Notice {
        level: NoticeLevel::Warning,
        text,
    })
}
