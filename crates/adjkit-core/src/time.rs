//! UTC clock and calendar helpers that need no date-time dependency.
//!
//! Everything here is UTC. Functions that read the clock are thin wrappers over pure
//! conversions, so callers can test their own logic with fixed inputs.

use std::time::{SystemTime, UNIX_EPOCH};

const SECS_PER_DAY: i64 = 86_400;

/// Returns the current time as whole seconds since the Unix epoch.
#[must_use]
pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Returns the current time as whole milliseconds since the Unix epoch.
#[must_use]
pub fn now_epoch_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Returns the number of whole days since the Unix epoch in UTC.
#[must_use]
pub fn today_utc_days() -> i64 {
    signed(now_epoch_secs()) / SECS_PER_DAY
}

/// Returns the current UTC day as `YYYY-MM-DD`.
#[must_use]
pub fn utc_today() -> String {
    let mut day = utc_now_rfc3339();
    day.truncate("YYYY-MM-DD".len());
    day
}

/// Returns the current UTC time as a compact `YYYYMMDDTHHMMSSZ` string, safe for file names.
#[must_use]
pub fn utc_now_compact() -> String {
    format_utc_compact(now_epoch_secs())
}

/// Returns the current UTC time as an RFC 3339 `YYYY-MM-DDTHH:MM:SSZ` string.
#[must_use]
pub fn utc_now_rfc3339() -> String {
    format_rfc3339(now_epoch_secs())
}

/// Formats epoch seconds as a compact `YYYYMMDDTHHMMSSZ` string, safe for file names.
#[must_use]
pub fn format_utc_compact(epoch_secs: u64) -> String {
    let (year, month, day, hour, minute, second) = civil(epoch_secs);
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// Formats epoch seconds as an RFC 3339 `YYYY-MM-DDTHH:MM:SSZ` string.
#[must_use]
pub fn format_rfc3339(epoch_secs: u64) -> String {
    let (year, month, day, hour, minute, second) = civil(epoch_secs);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Parses an RFC 3339 timestamp into seconds since the Unix epoch.
///
/// Accepts fractional seconds (which are dropped) and either `Z` or a numeric offset. Returns
/// `None` for anything else, including impossible dates.
#[must_use]
pub fn parse_rfc3339_epoch_secs(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let separators_match = bytes.len() >= 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && matches!(bytes[10], b'T' | b't' | b' ')
        && bytes[13] == b':'
        && bytes[16] == b':';
    if !separators_match {
        return None;
    }

    let year = i32::try_from(digits(bytes, 0, 4)?).ok()?;
    let month = u8::try_from(digits(bytes, 5, 2)?).ok()?;
    let day = u8::try_from(digits(bytes, 8, 2)?).ok()?;
    let (hour, minute, second) = (
        digits(bytes, 11, 2)?,
        digits(bytes, 14, 2)?,
        digits(bytes, 17, 2)?,
    );
    // Second 60 is a leap second, which RFC 3339 allows.
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }

    let mut zone = 19;
    if bytes[zone] == b'.' {
        let fraction = bytes[zone + 1..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if fraction == 0 {
            return None;
        }
        zone += 1 + fraction;
    }
    let offset_secs = parse_offset(bytes.get(zone..)?)?;

    let days = ymd_to_utc_days(year, month, day)?;
    Some(days * SECS_PER_DAY + hour * 3_600 + minute * 60 + second - offset_secs)
}

/// Converts days since the Unix epoch to a proleptic Gregorian `(year, month, day)`.
///
/// Uses Howard Hinnant's civil-from-days algorithm.
#[must_use]
pub fn utc_days_to_ymd(days: i64) -> (i32, u8, u8) {
    let z = days.saturating_add(719_468);
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = y + i64::from(month <= 2);

    let year = i32::try_from(year).unwrap_or(if year < 0 { i32::MIN } else { i32::MAX });
    let month = u8::try_from(month).unwrap_or(1);
    let day = u8::try_from(day).unwrap_or(1);
    (year, month, day)
}

/// Converts a proleptic Gregorian UTC date to days since the Unix epoch.
///
/// Returns `None` for invalid months or days. Uses Howard Hinnant's
/// days-from-civil algorithm.
#[must_use]
pub fn ymd_to_utc_days(year: i32, month: u8, day: u8) -> Option<i64> {
    if !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(i64::from(year), month);
    if day == 0 || day > max_day {
        return None;
    }

    let y = i64::from(year);
    let m = i64::from(month);
    let d = i64::from(day);
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era.checked_mul(146_097)?.checked_add(doe - 719_468)
}

fn civil(epoch_secs: u64) -> (i32, u8, u8, i64, i64, i64) {
    let secs = signed(epoch_secs);
    let (year, month, day) = utc_days_to_ymd(secs / SECS_PER_DAY);
    let of_day = secs % SECS_PER_DAY;
    (
        year,
        month,
        day,
        of_day / 3_600,
        of_day % 3_600 / 60,
        of_day % 60,
    )
}

fn signed(epoch_secs: u64) -> i64 {
    i64::try_from(epoch_secs).unwrap_or(i64::MAX)
}

fn digits(bytes: &[u8], start: usize, len: usize) -> Option<i64> {
    bytes.get(start..start + len)?.iter().try_fold(0, |n, &b| {
        b.is_ascii_digit().then(|| n * 10 + i64::from(b - b'0'))
    })
}

/// Parses `Z` or `+HH:MM` / `-HH:MM` into the seconds that the local time is ahead of UTC.
fn parse_offset(zone: &[u8]) -> Option<i64> {
    if matches!(zone, b"Z" | b"z") {
        return Some(0);
    }
    let sign = match zone.first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    if zone.len() != 6 || zone[3] != b':' {
        return None;
    }
    let (hours, minutes) = (digits(zone, 1, 2)?, digits(zone, 4, 2)?);
    (hours <= 23 && minutes <= 59).then_some(sign * (hours * 3_600 + minutes * 60))
}

fn days_in_month(year: i64, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip_through_epoch_days() {
        let samples = [
            (1970, 1, 1),
            (1969, 12, 31),
            (2000, 2, 29),
            (2024, 2, 29),
            (2026, 12, 15),
            (1900, 3, 1),
            (2100, 1, 1),
        ];
        for (year, month, day) in samples {
            let days = ymd_to_utc_days(year, month, day).expect("valid date");
            assert_eq!(utc_days_to_ymd(days), (year, month, day));
        }
        assert_eq!(ymd_to_utc_days(1970, 1, 1), Some(0));
        assert_eq!(ymd_to_utc_days(2000, 1, 1), Some(10_957));
    }

    #[test]
    fn impossible_dates_are_rejected() {
        for (year, month, day) in [
            (2026, 0, 1),
            (2026, 13, 1),
            (2026, 2, 29),
            (2026, 4, 31),
            (2026, 1, 0),
        ] {
            assert_eq!(ymd_to_utc_days(year, month, day), None);
        }
    }

    #[test]
    fn timestamps_format_and_parse_back() {
        assert_eq!(format_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_rfc3339(1_797_343_445), "2026-12-15T14:04:05Z");
        assert_eq!(format_utc_compact(1_797_343_445), "20261215T140405Z");
        for epoch in [0, 951_782_400, 1_797_343_445, 4_102_444_799] {
            let text = format_rfc3339(epoch);
            assert_eq!(
                parse_rfc3339_epoch_secs(&text),
                Some(i64::try_from(epoch).expect("fits"))
            );
        }
    }

    #[test]
    fn parses_fractions_and_offsets() {
        let expected = Some(1_797_343_445);
        for text in [
            "2026-12-15T14:04:05.123456Z",
            "2026-12-15T15:04:05+01:00",
            "2026-12-15T09:34:05.5-04:30",
            "2026-12-15 14:04:05z",
        ] {
            assert_eq!(parse_rfc3339_epoch_secs(text), expected, "{text}");
        }
        assert_eq!(parse_rfc3339_epoch_secs("1969-12-31T23:59:59Z"), Some(-1));
    }

    #[test]
    fn rejects_text_that_is_not_a_timestamp() {
        for text in [
            "",
            "2026-12-15",
            "2026-12-15T14:04:05",
            "2026-12-15T14:04:05.Z",
            "2026-12-15T24:04:05Z",
            "2026-02-30T14:04:05Z",
            "2026-12-15T14:04:05+0100",
            "2026-12-15T14:04:05Zjunk",
            "２０２６-12-15T14:04:05Z",
            "hello world, this is text",
        ] {
            assert_eq!(parse_rfc3339_epoch_secs(text), None, "{text}");
        }
    }

    #[test]
    fn the_clock_helpers_agree_with_each_other() {
        let before = now_epoch_secs();
        let stamp = parse_rfc3339_epoch_secs(&utc_now_rfc3339()).expect("own format parses");
        let after = now_epoch_millis() / 1_000;
        assert!((signed(before)..=signed(after)).contains(&stamp));
        assert_eq!(utc_now_compact().len(), 16);
        assert!(utc_days_to_ymd(today_utc_days()).0 >= 2024);
    }
}
