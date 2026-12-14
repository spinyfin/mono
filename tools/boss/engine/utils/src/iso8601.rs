//! Small ISO-8601 / epoch conversion helpers shared across
//! boss-engine. All date arithmetic delegates to `chrono` (already
//! a crate dependency); these functions only add the thin, call-site
//! specific acceptance rules chrono doesn't provide out of the box.
//!
//! Two parsers are exposed on purpose — they differ only in how
//! permissive they are, both routing through chrono:
//!
//! * [`parse_iso8601_to_epoch`] is **strict** — it requires a canonical
//!   `YYYY-MM-DDTHH:MM:SS[.fff]Z` value and rejects everything else
//!   (`+00:00` offsets, already-numeric strings, impossible dates) so
//!   the DB timestamp migration leaves those rows untouched.
//! * [`parse_iso8601_lenient`] is **lenient** — it accepts any RFC 3339
//!   value (any offset, `Z` or `+HH:MM`), matching what the GitHub API
//!   can return.

/// Format `epoch_secs` as a fixed-width ISO-8601 UTC string
/// (`YYYY-MM-DDTHH:MM:SSZ`). Because the format is fixed-width,
/// lexicographic string ordering matches chronological ordering — the
/// stale-worker sweep, for instance, builds a cutoff timestamp with this
/// and compares `last_event_at < cutoff` directly, with no date parsing.
///
/// Negative epochs (pre-1970) format correctly. Panics only for an
/// epoch outside chrono's supported range (roughly ±262,000 years),
/// which no real system/DB timestamp can reach.
pub fn format_epoch_iso8601(epoch_secs: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(epoch_secs, 0)
        .expect("epoch within chrono's supported range")
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

/// Relative elapsed phrase for a past epoch relative to `now_secs`
/// (e.g. `"3 days ago"`, `"2 hours ago"`, `"just now"`). Used by
/// user-facing pause banners so operators see elapsed duration rather
/// than a raw Zulu ISO timestamp. Returns `None` when `epoch_secs` is
/// in the future relative to `now_secs`.
///
/// Covers all ages (minutes through years) so callers do not need a
/// local-timezone absolute formatter — the workspace chrono dep is built
/// without the `clock` feature, so `chrono::Local` is unavailable.
pub fn format_elapsed_ago(epoch_secs: i64, now_secs: i64) -> Option<String> {
    let elapsed = now_secs.checked_sub(epoch_secs)?;
    if elapsed < 0 {
        return None;
    }
    let phrase = if elapsed < 60 {
        "just now".to_owned()
    } else if elapsed < 3600 {
        let n = elapsed / 60;
        if n == 1 {
            "1 minute ago".to_owned()
        } else {
            format!("{n} minutes ago")
        }
    } else if elapsed < 86_400 {
        let n = elapsed / 3600;
        if n == 1 {
            "1 hour ago".to_owned()
        } else {
            format!("{n} hours ago")
        }
    } else if elapsed < 86_400 * 30 {
        let n = elapsed / 86_400;
        if n == 1 {
            "1 day ago".to_owned()
        } else {
            format!("{n} days ago")
        }
    } else if elapsed < 86_400 * 365 {
        let n = elapsed / (86_400 * 30);
        if n <= 1 {
            "1 month ago".to_owned()
        } else {
            format!("{n} months ago")
        }
    } else {
        let n = elapsed / (86_400 * 365);
        if n <= 1 {
            "1 year ago".to_owned()
        } else {
            format!("{n} years ago")
        }
    };
    Some(phrase)
}

/// User-facing elapsed phrase for a pause banner title (e.g. `"3 days
/// ago"`, `"just now"`). Never emits a Zulu ISO string. Returns an empty
/// string when the epoch is in the future (caller keeps a bare subject).
pub fn format_paused_since_phrase(epoch_secs: i64, now_secs: i64) -> String {
    format_elapsed_ago(epoch_secs, now_secs).unwrap_or_default()
}

/// Strict parse of a canonical UTC timestamp
/// (`YYYY-MM-DDTHH:MM:SS[.fff]Z`, with a space also accepted in place of
/// the `T` separator) into Unix epoch seconds. Returns `None` for any
/// other shape — already-numeric strings, non-`Z` (offset) timestamps,
/// impossible calendar dates, or otherwise malformed values — so the DB
/// timestamp migration leaves those rows untouched.
///
/// The trailing-`Z` requirement is enforced here (chrono's own RFC 3339
/// parser would accept `+00:00` offsets, which this call site must
/// reject); chrono does the field parsing and date arithmetic. Fractional
/// seconds are truncated to whole seconds.
pub fn parse_iso8601_to_epoch(value: &str) -> Option<i64> {
    // Require an explicit trailing `Z`: this rejects numeric strings and
    // offset forms like `+00:00` before chrono ever sees the value.
    let body = value.trim().strip_suffix('Z')?;
    // Accept either `T` or a space between date and time; fractional
    // seconds are optional. chrono validates the calendar date and ranges.
    let naive = chrono::NaiveDateTime::parse_from_str(body, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| chrono::NaiveDateTime::parse_from_str(body, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()?;
    Some(naive.and_utc().timestamp())
}

/// Lenient parse of an RFC 3339 datetime string (e.g.
/// `"2026-05-17T10:00:00Z"`) to Unix seconds, used for GitHub API
/// timestamps. Unlike [`parse_iso8601_to_epoch`] it accepts any RFC 3339
/// offset (including `Z` and `+HH:MM`), matching what the GitHub API can
/// return. Fractional seconds are truncated to whole seconds.
pub fn parse_iso8601_lenient(s: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|dt| dt.timestamp())
}

/// Parse a stored timestamp in Unix seconds, RFC 3339, or legacy SQLite UTC
/// naive datetime (`YYYY-MM-DD HH:MM:SS[.fff]`) format.
pub fn parse_stored_timestamp(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    trimmed
        .parse::<i64>()
        .ok()
        .or_else(|| parse_iso8601_lenient(trimmed))
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f")
                .ok()
                .map(|naive| naive.and_utc().timestamp())
        })
}

/// Parse a `--since` / `--updated-since` / `--created-since` bound into Unix
/// epoch seconds, accepting the same formats as `bossctl logs --since`:
/// - relative compact durations (`30s`, `30m`, `6h`, `2d`, `2w`, `1h30m`)
///   measured backward from `now_secs`
/// - RFC 3339 timestamps (`2026-12-13T00:00:00Z`, `+00:00`, fractional secs)
/// - UTC calendar dates (`YYYY-MM-DD`, resolved to `00:00:00Z` of that day)
/// - bare non-negative Unix epoch integers (seconds if `< 10^12`, else
///   milliseconds truncated to whole seconds)
pub fn parse_since_epoch_secs(input: &str, now_secs: i64) -> Result<i64, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "could not parse {input:?} as a time bound: expected relative duration (30m/6h/2d/2w), \
             RFC3339 (e.g. 2026-07-01T00:00:00Z), YYYY-MM-DD, or Unix epoch"
        ));
    }
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        let n: u128 = trimmed
            .parse()
            .map_err(|_| format!("could not parse {input:?} as a Unix epoch: number out of range"))?;
        let secs = if n < 1_000_000_000_000 { n } else { n / 1_000 };
        return i64::try_from(secs)
            .map_err(|_| format!("could not parse {input:?} as a Unix epoch: timestamp out of range"));
    }
    if trimmed.len() == 10 && trimmed.as_bytes().get(4) == Some(&b'-') && trimmed.as_bytes().get(7) == Some(&b'-') {
        let date = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
            .map_err(|_| format!("could not parse {input:?} as a YYYY-MM-DD date"))?;
        return Ok(date
            .and_hms_opt(0, 0, 0)
            .expect("00:00:00 is always valid")
            .and_utc()
            .timestamp());
    }
    if let Some(epoch) = parse_iso8601_lenient(trimmed) {
        return Ok(epoch);
    }
    let secs = crate::duration::parse_compact_duration_secs(trimmed).map_err(|_| {
        format!(
            "could not parse {input:?} as a time bound: expected relative duration (30m/6h/2d/2w), \
             RFC3339 (e.g. 2026-07-01T00:00:00Z), YYYY-MM-DD, or Unix epoch"
        )
    })?;
    Ok(now_secs.saturating_sub(i64::try_from(secs).unwrap_or(i64::MAX)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_timestamps_accept_epochs_and_rfc3339() {
        for value in [
            "100",
            " 100 ",
            "1970-01-01T00:01:40Z",
            "1970-01-01T01:01:40.999+01:00",
            "1970-01-01 00:01:40",
            "1970-01-01 00:01:40.500",
        ] {
            assert_eq!(parse_stored_timestamp(value), Some(100), "value={value}");
        }
        assert_eq!(parse_stored_timestamp("-1"), Some(-1));
        for value in ["", "invalid", "9223372036854775808", "2025-02-29 00:00:00"] {
            assert_eq!(parse_stored_timestamp(value), None, "value={value}");
        }
    }

    // ── format_epoch_iso8601 ────────────────────────────────────────────────
    //
    // Expected strings are taken from an independent epoch->UTC converter,
    // NOT derived by re-reading the civil-date algorithm under test.

    #[test]
    fn format_epoch_unix_epoch_is_1970() {
        assert_eq!(format_epoch_iso8601(0), "1970-01-01T00:00:00Z");
    }

    #[test]
    fn format_epoch_known_modern_instant() {
        // 1700000000 == 2023-11-14T22:13:20Z (a well-known round epoch).
        assert_eq!(format_epoch_iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn format_epoch_leap_day() {
        // 2024 is a leap year; 1709164800 is exactly midnight of Feb 29.
        // Also exercises the m <= 2 February year-adjustment branch.
        assert_eq!(format_epoch_iso8601(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    #[test]
    fn format_epoch_year_month_boundary() {
        // One second before 2024-01-01T00:00:00Z (1704067200) rolls the
        // year, month, and day all back to the final second of 2023.
        assert_eq!(format_epoch_iso8601(1_704_067_199), "2023-12-31T23:59:59Z");
        assert_eq!(format_epoch_iso8601(1_704_067_200), "2024-01-01T00:00:00Z");
    }

    #[test]
    fn format_epoch_january_year_adjust_branch() {
        // A January instant exercises the m <= 2 branch with a non-zero
        // time-of-day. 1736944245 == 2025-01-15T12:30:45Z.
        assert_eq!(format_epoch_iso8601(1_736_944_245), "2025-01-15T12:30:45Z");
    }

    #[test]
    fn format_epoch_negative_pre_1970_wraps_time_of_day() {
        // Negative epochs must use Euclidean div/rem so the time-of-day
        // wraps to a positive value rather than going negative. One second
        // before the epoch is 1969-12-31T23:59:59Z.
        assert_eq!(format_epoch_iso8601(-1), "1969-12-31T23:59:59Z");
        // A full day before the epoch is exactly midnight of 1969-12-31.
        assert_eq!(format_epoch_iso8601(-86_400), "1969-12-31T00:00:00Z");
    }

    // ── round-trip (parse <-> format) ───────────────────────────────────────

    #[test]
    fn round_trip_parse_then_format() {
        // A parse followed by a format must reproduce the original string.
        let s = "2026-05-07T20:04:11Z";
        let ts = parse_iso8601_to_epoch(s).expect("valid timestamp");
        assert_eq!(format_epoch_iso8601(ts), s);
    }

    // ── parse_iso8601_to_epoch (strict) ─────────────────────────────────────

    #[test]
    fn parse_strict_handles_canonical_shapes() {
        // Reference epochs cross-checked with `date -u -d '...' +%s`.
        assert_eq!(parse_iso8601_to_epoch("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601_to_epoch("2026-05-07T18:55:45Z"), Some(1_778_180_145));
        // Fractional seconds are truncated, not rounded.
        assert_eq!(parse_iso8601_to_epoch("2026-05-07T18:55:45.000Z"), Some(1_778_180_145));
        assert_eq!(parse_iso8601_to_epoch("2026-05-07T18:55:45.999Z"), Some(1_778_180_145));
        // Already-canonical numeric strings are left untouched.
        assert_eq!(parse_iso8601_to_epoch("1778180145"), None);
        assert_eq!(parse_iso8601_to_epoch(""), None);
        // Non-UTC suffixes aren't supported (engine only writes Z).
        assert_eq!(parse_iso8601_to_epoch("2026-05-07T18:55:45+00:00"), None);
        // Malformed values fall through.
        assert_eq!(parse_iso8601_to_epoch("2026/05/07T18:55:45Z"), None);
        assert_eq!(parse_iso8601_to_epoch("2026-13-07T18:55:45Z"), None);
        // Impossible calendar dates are rejected (chrono validates the
        // day-of-month), leaving such rows untouched rather than silently
        // rolling them into the next month.
        assert_eq!(parse_iso8601_to_epoch("2026-02-30T00:00:00Z"), None);
        // A space in place of the `T` separator is accepted.
        assert_eq!(parse_iso8601_to_epoch("2026-05-07 18:55:45Z"), Some(1_778_180_145));
    }

    // ── format_elapsed_ago / format_paused_since_phrase ─────────────────────

    #[test]
    fn format_elapsed_ago_buckets() {
        let now = 1_700_000_000;
        assert_eq!(format_elapsed_ago(now, now).as_deref(), Some("just now"));
        assert_eq!(format_elapsed_ago(now - 30, now).as_deref(), Some("just now"));
        assert_eq!(format_elapsed_ago(now - 60, now).as_deref(), Some("1 minute ago"));
        assert_eq!(format_elapsed_ago(now - 180, now).as_deref(), Some("3 minutes ago"));
        assert_eq!(format_elapsed_ago(now - 3600, now).as_deref(), Some("1 hour ago"));
        assert_eq!(format_elapsed_ago(now - 7200, now).as_deref(), Some("2 hours ago"));
        assert_eq!(format_elapsed_ago(now - 86_400, now).as_deref(), Some("1 day ago"));
        assert_eq!(format_elapsed_ago(now - 3 * 86_400, now).as_deref(), Some("3 days ago"));
        assert_eq!(
            format_elapsed_ago(now - 40 * 86_400, now).as_deref(),
            Some("1 month ago")
        );
        assert_eq!(
            format_elapsed_ago(now - 90 * 86_400, now).as_deref(),
            Some("3 months ago")
        );
        assert_eq!(
            format_elapsed_ago(now - 400 * 86_400, now).as_deref(),
            Some("1 year ago")
        );
        // Future instants are rejected.
        assert_eq!(format_elapsed_ago(now + 10, now), None);
    }

    #[test]
    fn format_paused_since_phrase_is_relative_never_zulu() {
        let now = 1_700_000_000;
        assert_eq!(format_paused_since_phrase(now - 3 * 86_400, now), "3 days ago");
        assert_eq!(format_paused_since_phrase(now, now), "just now");
        let old = format_paused_since_phrase(now - 60 * 86_400, now);
        assert!(old.ends_with("ago"), "got {old}");
        assert!(!old.ends_with('Z'), "must not be Zulu ISO; got {old}");
        assert!(!old.contains('T'), "must not be ISO compact form; got {old}");
        // Future → empty so the banner keeps a bare subject line.
        assert_eq!(format_paused_since_phrase(now + 5, now), "");
    }

    // ── parse_iso8601_lenient (GitHub) ──────────────────────────────────────

    #[test]
    fn parse_lenient_known_epoch() {
        // 1970-01-01T00:00:00Z == 0
        assert_eq!(parse_iso8601_lenient("1970-01-01T00:00:00Z"), Some(0));
    }

    #[test]
    fn parse_lenient_known_date() {
        // 2026-05-17T10:00:00Z == 1_779_012_000
        let ts = parse_iso8601_lenient("2026-05-17T10:00:00Z").expect("valid timestamp");
        assert_eq!(ts, 1_779_012_000, "ts={ts}");
    }

    #[test]
    fn parse_lenient_rejects_malformed() {
        assert_eq!(parse_iso8601_lenient("not-a-date"), None);
        assert_eq!(parse_iso8601_lenient(""), None);
    }

    // ── strict and lenient agree on canonical GitHub-shaped input ───────────

    #[test]
    fn strict_and_lenient_agree_on_canonical_utc() {
        for s in ["1970-01-01T00:00:00Z", "2026-05-17T10:00:00Z", "2023-11-14T22:13:20Z"] {
            assert_eq!(
                parse_iso8601_to_epoch(s),
                parse_iso8601_lenient(s),
                "disagreement on {s}"
            );
        }
    }

    #[test]
    fn parse_since_epoch_secs_accepts_relative_rfc3339_date_and_epoch() {
        let now = 2_000_000_000;
        assert_eq!(parse_since_epoch_secs("30m", now).unwrap(), now - 1_800);
        assert_eq!(parse_since_epoch_secs("6h", now).unwrap(), now - 6 * 3_600);
        assert_eq!(parse_since_epoch_secs("2d", now).unwrap(), now - 2 * 86_400);
        assert_eq!(parse_since_epoch_secs("2W", now).unwrap(), now - 2 * 604_800);
        assert_eq!(
            parse_since_epoch_secs("2026-07-01T00:00:00Z", now).unwrap(),
            1_782_864_000
        );
        assert_eq!(parse_since_epoch_secs("2026-07-01", now).unwrap(), 1_782_864_000);
        assert_eq!(parse_since_epoch_secs("1700000000", now).unwrap(), 1_700_000_000);
        assert_eq!(parse_since_epoch_secs("1700000000500", now).unwrap(), 1_700_000_000);
        for bad in ["", "   ", "yesterday-ish", "2026-02-30", "-5m"] {
            assert!(parse_since_epoch_secs(bad, now).is_err(), "expected err for {bad:?}");
        }
    }
}
