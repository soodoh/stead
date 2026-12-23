//! Instants that Harnesses report, such as when a usage limit resets.

use serde::{Deserialize, Serialize};

/// An instant a Harness reported, in milliseconds since the Unix epoch.
///
/// [`ClockTick`](crate::adapter::ClockTick) is the current time that Steady passes to an
/// adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Timestamp(pub i64);

impl Timestamp {
    /// Creates a timestamp from milliseconds since the Unix epoch.
    pub const fn from_unix_millis(unix_millis: i64) -> Self {
        Self(unix_millis)
    }

    /// Returns milliseconds since the Unix epoch.
    pub const fn unix_millis(self) -> i64 {
        self.0
    }
}
