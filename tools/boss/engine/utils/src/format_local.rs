//! Convert between epoch timestamps and the process's local timezone.
//!
//! Storage is UTC epoch seconds or milliseconds; only display converts.
//! Conversion goes through `localtime_r`, so each timestamp uses the offset
//! that was in effect at that instant (a series that spans a DST change
//! stays correct). The workspace `chrono` dependency ships without the
//! `clock` feature, so `chrono::Local` is unavailable; `localtime_r` is
//! the in-process alternative and needs no subprocess.

use chrono::{Datelike, Duration, NaiveDateTime, Timelike};

fn offset_suffix(offset_s: i32) -> String {
    let sign = if offset_s < 0 { '-' } else { '+' };
    let abs = offset_s.unsigned_abs();
    format!("{sign}{:02}:{:02}", abs / 3_600, (abs % 3_600) / 60)
}

fn local_tm(epoch_s: i64) -> Option<libc::tm> {
    let secs: libc::time_t = epoch_s as libc::time_t;
    // SAFETY: `tm` is plain integers/pointers; zeroed is a valid
    // placeholder that `localtime_r` fully overwrites on success.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for the duration of the call.
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return None;
    }
    Some(tm)
}

fn strftime_tm(tm: &libc::tm, fmt: &std::ffi::CStr) -> Option<String> {
    let mut buf = [0u8; 64];
    // SAFETY: `buf` is valid for `buf.len()` bytes; `fmt` is NUL-terminated.
    let n = unsafe { libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), tm) };
    if n == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&buf[..n]).into_owned())
}

/// `2026-10-09 14:03:07 -0700` for an epoch-millisecond timestamp, in the
/// process's local timezone. Falls back to the raw milliseconds if the C
/// library can't convert it.
pub fn format_local_ms(ts_ms: i64) -> String {
    match local_tm(ts_ms.div_euclid(1000)).and_then(|tm| strftime_tm(&tm, c"%Y-%m-%d %H:%M:%S %z")) {
        Some(s) => s,
        None => format!("{ts_ms}ms"),
    }
}

/// RFC 3339-like `YYYY-MM-DDTHH:MM:SS±HH:MM` for an epoch-second timestamp,
/// in the process's local timezone. Falls back to Zulu ISO-8601 if the C
/// library can't convert it.
pub fn format_local_epoch(epoch_s: i64) -> String {
    match local_tm(epoch_s).and_then(|tm| {
        let datetime = strftime_tm(&tm, c"%Y-%m-%dT%H:%M:%S")?;
        let offset_s = i32::try_from(tm.tm_gmtoff).ok()?;
        Some(format!("{datetime}{}", offset_suffix(offset_s)))
    }) {
        Some(s) => s,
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
        // `tm_isdst` names a side of a transition; try each and keep the
        // readings that name exactly this wall time.
        [-1, 0, 1]
            .into_iter()
            .filter_map(|isdst| mktime_exact(candidate, isdst))
            .min()
    })
}

fn mktime_exact(wall: NaiveDateTime, isdst: i32) -> Option<i64> {
    // SAFETY: `tm` is plain integers/pointers; zeroed is valid.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = wall.year() - 1900;
    tm.tm_mon = i32::try_from(wall.month0()).ok()?;
    tm.tm_mday = i32::try_from(wall.day()).ok()?;
    tm.tm_hour = i32::try_from(wall.hour()).ok()?;
    tm.tm_min = i32::try_from(wall.minute()).ok()?;
    tm.tm_sec = i32::try_from(wall.second()).ok()?;
    tm.tm_isdst = isdst;
    let asked = (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec);
    // SAFETY: `tm` is a valid, exclusively borrowed struct.
    let secs = unsafe { libc::mktime(&mut tm) } as i64;
    let back = local_tm(secs)?;
    let got = (
        back.tm_year,
        back.tm_mon,
        back.tm_mday,
        back.tm_hour,
        back.tm_min,
        back.tm_sec,
    );
    (got == asked).then_some(secs)
}

/// Days since a fixed origin for the local calendar date in `tm`, so that
/// consecutive calendar days differ by one across DST and year boundaries.
fn civil_day(tm: &libc::tm) -> i64 {
    let previous_years = i64::from(tm.tm_year) + 1899;
    previous_years * 365 + previous_years / 4 - previous_years / 100 + previous_years / 400 + i64::from(tm.tm_yday)
}

/// A local time a person reads on a server-rendered page, bucketed by local
/// calendar day relative to `now_s` the same way the macOS app's
/// `FriendlyDate.format` is: `2:03 PM` today, `Yesterday 2 PM`,
/// `Tomorrow 2 PM`, `Thursday 2 PM` within six days, otherwise `Dec 9, 2 PM`,
/// with the year (`Dec 9, 2025, 2 PM`) when it differs. Outside today, `:00`
/// minutes are dropped.
pub fn format_local_friendly(epoch_s: i64, now_s: i64) -> String {
    local_tm(epoch_s)
        .zip(local_tm(now_s))
        .and_then(|(tm, now)| {
            let day_delta = civil_day(&tm) - civil_day(&now);
            if day_delta == 0 {
                return strftime_tm(&tm, c"%-I:%M %p");
            }
            let date = if tm.tm_year != now.tm_year {
                strftime_tm(&tm, c"%b %-d, %Y,")?
            } else {
                match day_delta {
                    -1 => "Yesterday".to_owned(),
                    1 => "Tomorrow".to_owned(),
                    -6..=6 => strftime_tm(&tm, c"%A")?,
                    _ => strftime_tm(&tm, c"%b %-d,")?,
                }
            };
            let time = if tm.tm_min == 0 {
                strftime_tm(&tm, c"%-I %p")?
            } else {
                strftime_tm(&tm, c"%-I:%M %p")?
            };
            Some(format!("{date} {time}"))
        })
        .unwrap_or_else(|| "unknown time".to_owned())
}

/// `Dec 9, 2026 at 2:03:07 PM GMT-07:00`: the exact local instant, for the
/// hover text behind [`format_local_friendly`].
pub fn format_local_exact(epoch_s: i64) -> String {
    local_tm(epoch_s)
        .and_then(|tm| {
            let datetime = strftime_tm(&tm, c"%b %-d, %Y at %-I:%M:%S %p")?;
            let offset_s = i32::try_from(tm.tm_gmtoff).ok()?;
            Some(format!("{datetime} GMT{}", offset_suffix(offset_s)))
        })
        .unwrap_or_else(|| "unknown time".to_owned())
}

fn local_month_start_epoch(year: i32, month: i32) -> Option<i64> {
    for hour in 0..6 {
        // SAFETY: `tm` is plain integers/pointers; zeroed is valid before initializing fields.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = year.checked_sub(1900)?;
        tm.tm_mon = month.checked_sub(1)?;
        tm.tm_mday = 1;
        tm.tm_hour = hour;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        tm.tm_isdst = -1;
        // SAFETY: `tm` points to a valid initialized struct for the call duration.
        let ts = unsafe { libc::mktime(&mut tm) };
        if ts != -1 && tm.tm_year == year - 1900 && tm.tm_mon == month - 1 && tm.tm_mday == 1 {
            return Some(ts as i64);
        }
    }
    None
}

/// Calendar month key (`YYYY-MM`) for `epoch_s` in the process's local timezone.
pub fn local_month_key(epoch_s: i64) -> Option<String> {
    let tm = local_tm(epoch_s)?;
    let year = tm.tm_year.checked_add(1900)?;
    let month = tm.tm_mon.checked_add(1)?;
    Some(format!("{year:04}-{month:02}"))
}

/// `(month_key, start_epoch_s, next_month_start_epoch_s)` for the local
/// calendar month containing `epoch_s`.
pub fn local_month_window(epoch_s: i64) -> Option<(String, i64, i64)> {
    let tm = local_tm(epoch_s)?;
    let year = tm.tm_year.checked_add(1900)?;
    let month = tm.tm_mon.checked_add(1)?;
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    Some((
        format!("{year:04}-{month:02}"),
        local_month_start_epoch(year, month)?,
        local_month_start_epoch(next_year, next_month)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_suffix_formats_negative_zero_and_positive() {
        assert_eq!(offset_suffix(-19_800), "-05:30");
        assert_eq!(offset_suffix(0), "+00:00");
        assert_eq!(offset_suffix(3_600), "+01:00");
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
    fn local_epoch(year: i32, month: i32, day: i32, hour: i32, minute: i32) -> i64 {
        // SAFETY: `tm` is plain integers/pointers; zeroed is valid.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = year - 1900;
        tm.tm_mon = month - 1;
        tm.tm_mday = day;
        tm.tm_hour = hour;
        tm.tm_min = minute;
        tm.tm_isdst = -1;
        // SAFETY: `tm` is a valid, exclusively borrowed struct.
        let secs = unsafe { libc::mktime(&mut tm) };
        secs as i64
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
        assert_eq!(
            civil_day(&local_tm(now).unwrap()) - civil_day(&local_tm(at).unwrap()),
            1
        );
    }

    #[test]
    fn exact_form_carries_seconds_and_a_gmt_offset() {
        let exact = format_local_exact(local_epoch(2026, 12, 14, 14, 5));
        assert!(exact.starts_with("Dec 14, 2026 at 2:05:00 PM GMT"), "{exact}");
        assert_eq!(exact.as_bytes()[exact.len() - 3], b':', "{exact}");
    }
}
