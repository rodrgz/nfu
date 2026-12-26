use std::time::{SystemTime, UNIX_EPOCH};

/// Formats the current time in UTC (`YYYY-MM-DDTHH:MM:SSZ`).
pub(crate) fn now_utc_iso8601() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        });
    format_unix_utc(seconds)
}

pub(crate) fn format_unix_utc(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let remainder = unix_seconds.rem_euclid(86_400);
    let hour = remainder / 3_600;
    let minute = (remainder % 3_600) / 60;
    let second = remainder % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

// Howard Hinnant's civil-from-days algorithm for the Gregorian calendar.
const fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days.saturating_add(719_468);
    let era = shifted.div_euclid(146_097);
    // `rem_euclid(146_097)` is mathematically in `0..146_097`, which fits in `u32`.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let day_of_era = shifted.rem_euclid(146_097) as u32;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = (year_of_era as i64).saturating_add(era.saturating_mul(400));
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_part = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_part + 2) / 5 + 1;
    let month = if month_part < 10 {
        month_part + 3
    } else {
        month_part - 9
    };
    let year = year.saturating_add(if month <= 2 { 1 } else { 0 });
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_utc_timestamps() {
        assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_utc(1_798_156_800), "2026-12-25T00:00:00Z");
        assert_eq!(format_unix_utc(-1), "1969-12-31T23:59:59Z");
        assert_eq!(format_unix_utc(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[test]
    fn civil_from_days_invariants_hold_across_wide_and_extreme_ranges() {
        let mut prev = None;
        // Sweep 1,000 years around the Unix epoch day-by-day for monotonicity and range invariants.
        for days in -200_000..=200_000 {
            let (year, month, day) = civil_from_days(days);
            assert!((1..=12).contains(&month), "invalid month for {days}");
            assert!((1..=31).contains(&day), "invalid day for {days}");
            if let Some(previous) = prev {
                assert!((year, month, day) > previous, "non-monotonic at day {days}");
            }
            prev = Some((year, month, day));
        }

        // Extreme i64 values must never panic or overflow.
        for extreme in [i64::MIN, i64::MIN + 1, i64::MAX - 1, i64::MAX] {
            let formatted = format_unix_utc(extreme);
            assert!(formatted.ends_with('Z'));
        }
    }
}
