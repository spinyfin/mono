//! Render an epoch timestamp in the process's local timezone.
//!
//! Storage is UTC epoch seconds or milliseconds; only display converts.
//! Conversion goes through `localtime_r`, so each timestamp uses the offset
//! that was in effect at that instant (a series that spans a DST change
//! stays correct). The workspace `chrono` dependency ships without the
//! `clock` feature, so `chrono::Local` is unavailable; `localtime_r` is
//! the in-process alternative and needs no subprocess.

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

/// `Dec 9, 2:03 PM` in the process's local timezone, for server-rendered
/// pages a person reads. The year appears only when it differs from
/// `now_s`'s (`Dec 9, 2025, 2:03 PM`).
pub fn format_local_friendly(epoch_s: i64, now_s: i64) -> String {
    local_tm(epoch_s)
        .and_then(|tm| {
            let same_year = local_tm(now_s).is_some_and(|now| now.tm_year == tm.tm_year);
            let fmt = if same_year {
                c"%b %-d, %-I:%M %p"
            } else {
                c"%b %-d, %Y, %-I:%M %p"
            };
            strftime_tm(&tm, fmt)
        })
        .unwrap_or_else(|| "unknown time".to_owned())
}

/// `Dec 9, 2026 at 2:03:07 PM -0700`: the exact local instant, for the hover
/// text behind [`format_local_friendly`].
pub fn format_local_exact(epoch_s: i64) -> String {
    local_tm(epoch_s)
        .and_then(|tm| strftime_tm(&tm, c"%b %-d, %Y at %-I:%M:%S %p %z"))
        .unwrap_or_else(|| "unknown time".to_owned())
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

    #[test]
    fn friendly_form_names_the_year_only_when_it_differs() {
        // Mid-November 2023 in every timezone.
        let at = 1_700_000_000;
        assert!(!format_local_friendly(at, at + 3_600).contains("2023"));
        assert!(format_local_friendly(at, at + 366 * 86_400).contains(", 2023, "));
        assert!(format_local_exact(at).contains(", 2023 at "));
    }
}
