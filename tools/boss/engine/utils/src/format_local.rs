//! Convert between epoch timestamps and the process's local timezone.
//!
//! Storage is UTC epoch seconds or milliseconds; only display converts.
//! Conversion goes through `chrono::Local`, so each timestamp uses the offset
//! that was in effect at that instant (a series that spans a DST change
//! stays correct), and a change of the system time zone is picked up while
//! the process runs.

use chrono::{DateTime, Datelike, Duration, Local, MappedLocalTime, NaiveDate, NaiveDateTime, TimeZone, Timelike};

fn local_dt(epoch_s: i64) -> Option<DateTime<Local>> {
    Local.timestamp_opt(epoch_s, 0).single()
}

fn earliest_local_epoch(wall: NaiveDateTime) -> Option<i64> {
    let matches = |dt: DateTime<Local>| {
        let ts = dt.timestamp();
        local_dt(ts).is_some_and(|d| d.naive_local() == wall).then_some(ts)
    };
    match Local.from_local_datetime(&wall) {
        MappedLocalTime::Single(dt) => matches(dt),
        // chrono 0.4's Unix `Local` orders `Ambiguous` by ascending UTC offset
        // instead of ascending instant, and treats the end of a fall-back
        // repeat as inclusive, so round-trip each candidate and take the
        // smallest matching epoch timestamp.
        MappedLocalTime::Ambiguous(a, b) => [a, b].into_iter().filter_map(matches).min(),
        MappedLocalTime::None => None,
    }
}

/// Format a UTC offset in seconds with truncation to whole minutes, matching
/// the previous `offset_suffix` helper and macOS `strftime("%z")`.
/// chrono's `%z` / `%:z` round sub-minute offsets instead of truncating.
fn offset_suffix(offset_s: i32, colon: bool) -> String {
    let sign = if offset_s < 0 { '-' } else { '+' };
    let abs = offset_s.unsigned_abs();
    let sep = if colon { ":" } else { "" };
    format!("{sign}{:02}{sep}{:02}", abs / 3_600, (abs % 3_600) / 60)
}

/// `2026-10-09 14:03:07 -0700` for an epoch-millisecond timestamp, in the
/// process's local timezone. Falls back to the raw milliseconds if it can't
/// be converted.
pub fn format_local_ms(ts_ms: i64) -> String {
    match local_dt(ts_ms.div_euclid(1000)) {
        Some(dt) => {
            let off = offset_suffix(dt.offset().local_minus_utc(), false);
            format!("{} {off}", dt.format("%Y-%m-%d %H:%M:%S"))
        }
        None => format!("{ts_ms}ms"),
    }
}

/// RFC 3339-like `YYYY-MM-DDTHH:MM:SS±HH:MM` for an epoch-second timestamp,
/// in the process's local timezone. Falls back to Zulu ISO-8601 if it can't
/// be converted.
pub fn format_local_epoch(epoch_s: i64) -> String {
    match local_dt(epoch_s) {
        Some(dt) => {
            let off = offset_suffix(dt.offset().local_minus_utc(), true);
            format!("{}{off}", dt.format("%Y-%m-%dT%H:%M:%S"))
        }
        None => crate::iso8601::format_epoch_iso8601(epoch_s),
    }
}

/// Read a local `YYYY-MM-DD HH:MM[:SS]` (or `T`-separated) wall-clock time,
/// with the offset in force on that date. `None` when it is not one.
///
/// The DST policy is [`crate::local_time::resolve_local_to_utc`]'s: a repeated
/// time means its first occurrence, and a skipped one the first time after the
/// gap.
pub fn parse_local_datetime(value: &str) -> Option<i64> {
    let value = value.trim().replacen('T', " ", 1);
    let wall = NaiveDateTime::parse_from_str(&value, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(&value, "%Y-%m-%d %H:%M"))
        .ok()?;
    (0..=crate::local_time::MAX_GAP_ADVANCE_MINUTES).find_map(|minutes| {
        let candidate = wall.checked_add_signed(Duration::minutes(minutes))?;
        earliest_local_epoch(candidate)
    })
}

/// A local time a person reads on a server-rendered page, bucketed by local
/// calendar day relative to `now_s` the same way the macOS app's
/// `FriendlyDate.format` is: `2:03 PM` today, `Yesterday 2 PM`,
/// `Tomorrow 2 PM`, `Thursday 2 PM` within six days, otherwise `Dec 9, 2 PM`,
/// with the year (`Dec 9, 2025, 2 PM`) when it differs. Outside today, `:00`
/// minutes are dropped.
pub fn format_local_friendly(epoch_s: i64, now_s: i64) -> String {
    let (Some(dt), Some(now)) = (local_dt(epoch_s), local_dt(now_s)) else {
        return "unknown time".to_owned();
    };
    let day_delta = dt.date_naive().signed_duration_since(now.date_naive()).num_days();
    if day_delta == 0 {
        return dt.format("%-I:%M %p").to_string();
    }
    let date = if dt.year() != now.year() {
        dt.format("%b %-d, %Y,").to_string()
    } else {
        match day_delta {
            -1 => "Yesterday".to_owned(),
            1 => "Tomorrow".to_owned(),
            -6..=6 => dt.format("%A").to_string(),
            _ => dt.format("%b %-d,").to_string(),
        }
    };
    let time = if dt.minute() == 0 {
        dt.format("%-I %p")
    } else {
        dt.format("%-I:%M %p")
    };
    format!("{date} {time}")
}

/// `Dec 9, 2026 at 2:03:07 PM GMT-07:00`: the exact local instant, for the
/// hover text behind [`format_local_friendly`].
pub fn format_local_exact(epoch_s: i64) -> String {
    local_dt(epoch_s)
        .map(|dt| {
            let off = offset_suffix(dt.offset().local_minus_utc(), true);
            format!("{} GMT{off}", dt.format("%b %-d, %Y at %-I:%M:%S %p"))
        })
        .unwrap_or_else(|| "unknown time".to_owned())
}

fn local_day_start_epoch(date: NaiveDate) -> Option<i64> {
    // A midnight skipped by DST resolves to the first valid hour after it.
    (0..6).find_map(|hour| {
        let wall = date.and_hms_opt(hour, 0, 0)?;
        earliest_local_epoch(wall)
    })
}

fn local_month_start_epoch(year: i32, month: u32) -> Option<i64> {
    local_day_start_epoch(NaiveDate::from_ymd_opt(year, month, 1)?)
}

/// Calendar month key (`YYYY-MM`) for `epoch_s` in the process's local timezone.
pub fn local_month_key(epoch_s: i64) -> Option<String> {
    let dt = local_dt(epoch_s)?;
    Some(format!("{:04}-{:02}", dt.year(), dt.month()))
}

/// `(month_key, start_epoch_s, next_month_start_epoch_s)` for the local
/// calendar month containing `epoch_s`.
pub fn local_month_window(epoch_s: i64) -> Option<(String, i64, i64)> {
    let dt = local_dt(epoch_s)?;
    let (year, month) = (dt.year(), dt.month());
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    Some((
        format!("{year:04}-{month:02}"),
        local_month_start_epoch(year, month)?,
        local_month_start_epoch(next_year, next_month)?,
    ))
}

pub fn local_week_window(epoch_s: i64) -> Option<(String, i64, i64)> {
    let dt = local_dt(epoch_s)?;
    let monday = dt.date_naive() - Duration::days(i64::from(dt.weekday().num_days_from_monday()));
    let next_monday = monday + Duration::days(7);
    Some((
        monday.format("%Y-%m-%d").to_string(),
        local_day_start_epoch(monday)?,
        local_day_start_epoch(next_monday)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_suffix_truncates_subminute_offsets() {
        assert_eq!(offset_suffix(-2_670, false), "-0044");
        assert_eq!(offset_suffix(-2_670, true), "-00:44");
        assert_eq!(offset_suffix(2_670, false), "+0044");
        assert_eq!(offset_suffix(2_670, true), "+00:44");
        assert_eq!(offset_suffix(-19_800, true), "-05:30");
        assert_eq!(offset_suffix(0, true), "+00:00");
        assert_eq!(offset_suffix(3_600, true), "+01:00");
    }

    #[test]
    fn format_local_ms_renders_a_date_time_and_numeric_offset() {
        let s = format_local_ms(1_700_000_000_000);
        // Timezone-independent shape: `YYYY-MM-DD HH:MM:SS ±ZZZZ`.
        let bytes = s.as_bytes();
        assert_eq!(s.len(), 25, "unexpected rendering {s:?}");
        assert_eq!(bytes[4], b'-');
        assert_eq!(bytes[10], b' ');
        assert_eq!(bytes[13], b':');
        assert!(bytes[20] == b'+' || bytes[20] == b'-', "offset sign in {s:?}");
    }

    #[test]
    fn format_local_epoch_renders_rfc3339_like_with_colon_offset() {
        let s = format_local_epoch(1_700_000_000);
        // Timezone-independent shape: `YYYY-MM-DDTHH:MM:SS±HH:MM`.
        let bytes = s.as_bytes();
        assert_eq!(s.len(), 25, "unexpected rendering {s:?}");
        assert_eq!(bytes[10], b'T');
        assert!(bytes[19] == b'+' || bytes[19] == b'-', "offset sign in {s:?}");
        assert_eq!(bytes[22], b':');
    }

    #[test]
    fn format_local_ms_and_epoch_agree_on_the_civil_clock() {
        let ms = format_local_ms(1_700_000_000_000);
        let epoch = format_local_epoch(1_700_000_000);
        // Same date and time-of-day; offset punctuation differs (` -0700` vs `-07:00`).
        assert_eq!(&ms[..19], &epoch[..19].replace('T', " "));
    }

    /// Epoch seconds for a wall-clock time in the process's timezone, so the
    /// expected renderings hold wherever the test runs.
    fn local_epoch(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
        let wall = NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap();
        earliest_local_epoch(wall).unwrap()
    }

    #[test]
    fn friendly_form_buckets_by_local_calendar_day() {
        // Monday, Dec 14, 2026.
        let now = local_epoch(2026, 12, 14, 9, 0);
        for ((year, month, day, hour, minute), expected) in [
            ((2026, 12, 14, 14, 0), "2:00 PM"),
            ((2026, 12, 14, 0, 5), "12:05 AM"),
            ((2026, 12, 13, 23, 55), "Yesterday 11:55 PM"),
            ((2026, 12, 15, 14, 0), "Tomorrow 2 PM"),
            ((2026, 12, 12, 16, 30), "Saturday 4:30 PM"),
            ((2026, 12, 8, 14, 0), "Tuesday 2 PM"),
            ((2026, 12, 20, 14, 0), "Sunday 2 PM"),
            ((2026, 12, 7, 14, 0), "Dec 7, 2 PM"),
            ((2026, 12, 21, 14, 5), "Dec 21, 2:05 PM"),
            ((2025, 12, 14, 14, 0), "Dec 14, 2025, 2 PM"),
        ] {
            let at = local_epoch(year, month, day, hour, minute);
            assert_eq!(format_local_friendly(at, now), expected);
        }
    }

    #[test]
    fn friendly_form_counts_days_across_a_year_boundary() {
        let now = local_epoch(2027, 1, 1, 9, 0);
        let at = local_epoch(2026, 12, 31, 20, 0);
        assert_eq!(format_local_friendly(at, now), "Dec 31, 2026, 8 PM");
    }

    #[test]
    fn exact_form_carries_seconds_and_a_gmt_offset() {
        let exact = format_local_exact(local_epoch(2026, 12, 14, 14, 5));
        assert!(exact.starts_with("Dec 14, 2026 at 2:05:00 PM GMT"), "{exact}");
        assert_eq!(exact.as_bytes()[exact.len() - 3], b':', "{exact}");
    }
}
