//! Timestamps as text, without a date library.

use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|since| since.as_millis() as u64).unwrap_or(0)
}

/// Milliseconds since the epoch as ISO 8601 in UTC, such as
/// `2026-11-30T19:46:49.565Z`, the form JavaScript's `toISOString` gives.
pub fn iso8601(ms: u64) -> String {
    let (seconds, millis) = (ms / 1000, ms % 1000);
    let days = (seconds / 86_400) as i64;
    let (hour, minute, second) = ((seconds / 3600) % 24, (seconds / 60) % 60, seconds % 60);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 { shifted_month + 3 } else { shifted_month - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Read an ISO 8601 time, such as `2026-11-30T19:46:49.565Z` or
/// `2026-11-30T20:46:49+01:00`, as milliseconds since the epoch. A time
/// with no zone is taken as UTC, and a date alone as its midnight.
pub fn parse_iso8601(text: &str) -> Option<i64> {
    let text = text.trim();
    let (date, time) = match text.split_once(['T', 't', ' ']) {
        Some((date, time)) => (date, Some(time)),
        None => (text, None),
    };
    let mut date_parts = date.splitn(3, '-').map(|part| part.parse::<i64>().ok());
    let (year, month, day) = (date_parts.next()??, date_parts.next()??, date_parts.next()??);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || date.len() != 10 {
        return None;
    }
    // Days from 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let shifted_year = if month <= 2 { year - 1 } else { year };
    let era = shifted_year.div_euclid(400);
    let year_of_era = shifted_year.rem_euclid(400);
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;

    let mut ms = days * 86_400_000;
    if let Some(time) = time {
        // The zone, if any, starts at Z or at a sign.
        let zone_at = time.find(['Z', 'z', '+', '-']).unwrap_or(time.len());
        let (clock, zone) = time.split_at(zone_at);
        let (clock, fraction) = clock.split_once('.').unwrap_or((clock, ""));
        let mut clock_parts = clock.splitn(3, ':').map(|part| part.parse::<i64>().ok());
        let (hour, minute) = (clock_parts.next()??, clock_parts.next()??);
        let second = clock_parts.next().unwrap_or(Some(0))?;
        if !(0..=24).contains(&hour) || !(0..60).contains(&minute) || !(0..=60).contains(&second) {
            return None;
        }
        let digits: String = fraction.chars().chain("000".chars()).take(3).collect();
        let millis = if fraction.is_empty() { 0 } else { digits.parse::<i64>().ok()? };
        ms += ((hour * 60 + minute) * 60 + second) * 1000 + millis;
        if zone.len() > 1 {
            let sign = if zone.starts_with('-') { -1 } else { 1 };
            let digits: String = zone[1..].chars().filter(char::is_ascii_digit).collect();
            if digits.len() != 4 && digits.len() != 2 {
                return None;
            }
            let hours = digits[..2].parse::<i64>().ok()?;
            let minutes = digits.get(2..4).map_or(Some(0), |m| m.parse::<i64>().ok())?;
            ms -= sign * (hours * 60 + minutes) * 60_000;
        }
    }
    Some(ms)
}

/// Seconds since the epoch as the calendar date where the user is, such as
/// `2026-11-30`, or `None` for a time the system cannot convert.
pub fn local_date(seconds: i64) -> Option<String> {
    let time: libc::time_t = seconds;
    // SAFETY: `localtime_r` writes only into `parts`, which it is given.
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&time, &mut parts) }.is_null() {
        return None;
    }
    Some(format!("{:04}-{:02}-{:02}", parts.tm_year + 1900, parts.tm_mon + 1, parts.tm_mday))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_dates_are_read_back() {
        for ms in [0, 951_782_400_000, 1_796_068_009_565, 4_102_444_799_999] {
            assert_eq!(parse_iso8601(&iso8601(ms)), Some(ms as i64));
        }
        assert_eq!(parse_iso8601("2026-01-02T03:04:05Z"), Some(1_767_323_045_000));
        assert_eq!(parse_iso8601("2026-01-02T03:04:05.5Z"), Some(1_767_323_045_500));
        assert_eq!(parse_iso8601("2026-01-02T03:04:05.123456789Z"), Some(1_767_323_045_123));
        assert_eq!(parse_iso8601("2026-01-02T04:04:05+01:00"), Some(1_767_323_045_000));
        assert_eq!(parse_iso8601("2026-01-01T22:04:05-0500"), Some(1_767_323_045_000));
        assert_eq!(parse_iso8601("2026-01-02T03:04"), Some(1_767_323_040_000));
        assert_eq!(parse_iso8601("2026-01-02"), Some(1_767_312_000_000));
        assert_eq!(parse_iso8601("1969-12-31T23:59:59Z"), Some(-1000));
        for bad in
            ["", "yesterday", "2026-13-01", "2026-1-2", "2026-01-02T25:00:00Z", "2026-01-02Tnoon"]
        {
            assert_eq!(parse_iso8601(bad), None, "{bad}");
        }
    }

    #[test]
    fn iso_dates() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso8601(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(iso8601(1_796_068_009_565), "2026-11-30T19:46:49.565Z");
        assert_eq!(iso8601(4_102_444_799_999), "2099-12-31T23:59:59.999Z");
    }

    #[test]
    fn local_dates_are_calendar_dates() {
        // Noon UTC on 2 January is the 1st, 2nd or 3rd somewhere.
        let date = local_date(1_767_355_200).unwrap();
        assert!(["2026-01-01", "2026-01-02", "2026-01-03"].contains(&date.as_str()), "{date}");
    }
}
