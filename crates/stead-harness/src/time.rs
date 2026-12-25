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

    /// Parses an RFC 3339 instant. A space may stand in for the `T`, as in SQLite.
    pub(crate) fn from_rfc3339(text: &str) -> Option<Self> {
        let number = |from: usize, to: usize| -> Option<i64> {
            let digits = text.get(from..to)?;
            let all_digits = digits.bytes().all(|byte| byte.is_ascii_digit());
            all_digits.then(|| digits.parse().ok())?
        };
        let separators = [(4, "-"), (7, "-"), (13, ":"), (16, ":")];
        if !separators
            .iter()
            .all(|&(at, separator)| text.get(at..=at) == Some(separator))
            || !matches!(text.get(10..11)?, "T" | "t" | " ")
        {
            return None;
        }
        let days = days_since_epoch(number(0, 4)?, number(5, 7)?, number(8, 10)?)?;
        let (hours, minutes, seconds) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
        if hours > 23 || minutes > 59 || seconds > 60 {
            return None;
        }

        let rest = text.get(19..)?;
        let fraction_len = rest.strip_prefix('.').map_or(0, |fraction| {
            1 + fraction.bytes().take_while(u8::is_ascii_digit).count()
        });
        let (fraction, offset) = rest.split_at(fraction_len);
        let millis = format!("{:0<3.3}", fraction.trim_start_matches('.'));
        let millis: i64 = millis.parse().ok()?;
        let offset_minutes = match offset.as_bytes() {
            b"Z" | b"z" => 0,
            [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
                let hours: i64 = offset[1..3].parse().ok()?;
                let minutes: i64 = offset[4..6].parse().ok()?;
                let minutes = hours * 60 + minutes;
                if *sign == b'-' { -minutes } else { minutes }
            }
            _ => return None,
        };
        let minutes = (days * 24 + hours) * 60 + minutes - offset_minutes;
        Some(Self((minutes * 60 + seconds) * 1000 + millis))
    }
}

/// Whether a text is a day that exists, as `YYYY-MM-DD`.
pub(crate) fn is_date(text: &str) -> bool {
    let midnight = format!("{text}T00:00:00Z");
    if text.len() != 10 || Timestamp::from_rfc3339(&midnight).is_none() {
        return false;
    }
    let number = |digits: &str| digits.parse::<u32>().unwrap_or(0);
    let year = number(&text[..4]);
    let is_leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let last = match &text[5..7] {
        "02" => 28 + u32::from(is_leap),
        "04" | "06" | "09" | "11" => 30,
        _ => 31,
    };
    (1..=last).contains(&number(&text[8..]))
}

/// Whether a text is an RFC 3339 instant on a day that exists.
pub(crate) fn is_date_time(text: &str) -> bool {
    Timestamp::from_rfc3339(text).is_some()
        && text.get(..10).is_some_and(is_date)
        && text.as_bytes().get(10) != Some(&b' ')
}

/// Days from 1970-01-01 to a Gregorian date, or `None` when the month or day is out of range.
fn days_since_epoch(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Years that start in March put the leap day last.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let leap_days = year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    let day_of_year = (153 * month + 2) / 5 + day - 1;
    // 719_468 days lie between 0000-03-01 and 1970-01-01.
    Some(year * 365 + leap_days + day_of_year - 719_468)
}

#[cfg(test)]
mod tests {
    use super::{Timestamp, is_date, is_date_time};

    #[test]
    fn only_days_that_exist_are_dates() {
        for date in ["2024-02-29", "2000-02-29", "2026-12-31", "2026-04-30"] {
            assert!(is_date(date), "{date}");
            assert!(is_date_time(&format!("{date}T10:00:00+01:00")), "{date}");
        }
        for other in [
            "2026-02-29",
            "1900-02-29",
            "2026-04-31",
            "2026-13-01",
            "26-1-1",
            "",
        ] {
            assert!(!is_date(other), "{other}");
            assert!(!is_date_time(&format!("{other}T10:00:00Z")), "{other}");
        }
        assert!(!is_date_time("2026-12-31"));
        assert!(!is_date_time("2026-12-31 10:00:00Z"));
    }

    #[test]
    fn rfc3339_instants_become_unix_milliseconds() {
        // Expected values from GNU `date -d <text> +%s%3N`.
        let cases = [
            ("1970-01-01T00:00:00Z", 0),
            ("2026-12-20T18:05:08Z", 1_797_789_908_000),
            ("2026-12-20T10:05:08-08:00", 1_797_789_908_000),
            ("2026-12-20 18:05:08.25+00:00", 1_797_789_908_250),
            ("2024-02-29T12:00:00.123456789+05:30", 1_709_188_200_123),
            ("0001-01-01 00:00:00+00:00", -62_135_596_800_000),
        ];
        for (text, millis) in cases {
            assert_eq!(
                Timestamp::from_rfc3339(text),
                Some(Timestamp(millis)),
                "{text}"
            );
        }
    }

    #[test]
    fn text_that_is_no_instant_is_refused() {
        for text in [
            "",
            "2026-12-20",
            "2026-12-20T18:05:08",
            "2026-13-20T18:05:08Z",
            "2026-12-20T24:05:08Z",
            "2026-12-20T18:05:08+0800",
            "+026-12-20T18:05:08Z",
            "2026-12-20T18:05:0éZ",
        ] {
            assert_eq!(Timestamp::from_rfc3339(text), None, "{text}");
        }
    }
}
