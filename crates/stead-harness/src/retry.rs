//! What a notice says of a request to the model that a Harness will send again.

/// A request that failed, as far as the Harness says.
#[derive(Debug, Default)]
pub(crate) struct Retry {
    /// How long the Harness waits first, in milliseconds.
    pub(crate) delay_ms: Option<u64>,
    /// Which retry this is, from 1.
    pub(crate) attempt: Option<u32>,
    /// How many there are at most.
    pub(crate) most: Option<u32>,
}

impl Retry {
    /// The text of the notice, where `reason` says what went wrong.
    pub(crate) fn notice(&self, reason: &str) -> String {
        let retrying = match self.delay_ms {
            Some(millis @ 1..) => format!("retrying in {}", delay(millis)),
            Some(0) | None => "retrying".to_owned(),
        };
        let attempt = match (self.attempt, self.most) {
            (Some(attempt @ 2..), Some(most)) => format!(" (attempt {attempt} of {most})"),
            (Some(attempt @ 2..), None) => format!(" (attempt {attempt})"),
            _ => String::new(),
        };
        format!("{reason} · {retrying}{attempt}")
    }
}

fn delay(millis: u64) -> String {
    let seconds = millis.saturating_add(500).div_euclid(1000).max(1);
    match (seconds / 3600, seconds / 60 % 60, seconds % 60) {
        (0, 0, seconds) => format!("{seconds}s"),
        (0, minutes, seconds) => format!("{minutes}m {seconds:02}s"),
        (hours, minutes, _) => format!("{hours}h {minutes:02}m"),
    }
}
