//! Lengths of time as workflows write them, such as `"3 seconds"`, `"5m"` or `"45 minutes"`.

use std::time::Duration;

const MINUTE: u64 = 60 * 1000;
const HOUR: u64 = 60 * MINUTE;

/// Reads a whole number and a unit. There may be spaces between the two.
pub(crate) fn parse_duration(text: &str) -> Option<Duration> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let (count, unit) = text.split_at(digits);
    let millis: u64 = match unit.trim_start_matches(' ') {
        "ms" | "millisecond" | "milliseconds" => 1,
        "s" | "second" | "seconds" => 1000,
        "m" | "minute" | "minutes" => MINUTE,
        "h" | "hour" | "hours" => HOUR,
        "d" | "day" | "days" => 24 * HOUR,
        _ => return None,
    };
    let total = count.parse::<u64>().ok()?.checked_mul(millis)?;
    // Times are signed milliseconds, so nothing longer can ever be due.
    i64::try_from(total).ok()?;
    Some(Duration::from_millis(total))
}

/// The time `wait` after `now`, in milliseconds since the Unix epoch.
pub(crate) fn after(now: i64, wait: Duration) -> i64 {
    now.saturating_add(i64::try_from(wait.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_short_and_long_units() {
        for (text, seconds) in [
            ("3 seconds", 3),
            ("1 second", 1),
            ("0s", 0),
            ("5m", 300),
            ("45 minutes", 2700),
            ("1 minute", 60),
            ("2h", 7200),
            ("1 hour", 3600),
            ("7 days", 604_800),
        ] {
            let expected = Some(Duration::from_secs(seconds));
            assert_eq!(parse_duration(text), expected, "{text}");
        }
        assert_eq!(parse_duration("250ms"), Some(Duration::from_millis(250)));
    }

    #[test]
    fn refuses_anything_else() {
        for text in [
            "",
            "5",
            "minutes",
            "-5 minutes",
            "+5m",
            "1.5h",
            "5 fortnights",
            "5 minutes ago",
            "99999999999999999999s",
            "9999999999999999d",
        ] {
            assert_eq!(parse_duration(text), None, "{text}");
        }
    }
}
