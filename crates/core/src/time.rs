//! Calendar dates and times from epoch counts, for drivers whose wire
//! formats send numbers (CQL, BigQuery, Snowflake).

/// Days since 1970-01-01 → `YYYY-MM-DD` (proleptic Gregorian).
pub fn date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Nanoseconds since midnight → `HH:MM:SS` plus `digits` fraction digits
/// (none when `digits` is 0).
pub fn time_of_day(nanos: i64, digits: usize) -> String {
    let secs = nanos.div_euclid(1_000_000_000);
    let frac = nanos.rem_euclid(1_000_000_000);
    let mut text = format!("{:02}:{:02}:{:02}", secs / 3600 % 24, secs / 60 % 60, secs % 60);
    if digits > 0 {
        let frac = format!("{frac:09}");
        text.push('.');
        text.push_str(&frac[..digits.min(9)]);
    }
    text
}

/// Seconds and nanoseconds since the epoch → `YYYY-MM-DD HH:MM:SS[.fff…]`.
pub fn timestamp(seconds: i64, nanos: u32, digits: usize) -> String {
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400) * 1_000_000_000 + nanos as i64;
    format!("{} {}", date(days), time_of_day(of_day, digits))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_epoch_counts() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(20_455), "2026-01-02");
        assert_eq!(date(-1), "1969-12-31");
        assert_eq!(timestamp(1_767_323_045, 123_000_000, 3), "2026-01-02 03:04:05.123");
        assert_eq!(timestamp(-1, 0, 0), "1969-12-31 23:59:59");
        assert_eq!(time_of_day(3_723_500_000_000, 6), "01:02:03.500000");
    }
}
