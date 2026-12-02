//! Shared local-time rendering for human CLI output.
//!
//! Each timestamp is converted with `localtime_r` (via
//! [`boss_engine_utils::format_local`]), so a value on the other side of a
//! DST transition from "now" still uses the offset that applied at that
//! instant. Pass `--utc` for Zulu ISO-8601.

use crate::CliError;

pub(crate) struct DisplayTz {
    pub(crate) utc: bool,
    pub(crate) label: String,
}

pub(crate) fn resolve_display_tz(force_utc: bool) -> DisplayTz {
    if force_utc {
        DisplayTz {
            utc: true,
            label: "UTC".to_owned(),
        }
    } else {
        DisplayTz {
            utc: false,
            label: "this host's local time".to_owned(),
        }
    }
}

pub(crate) fn format_epoch(epoch_s: i64, tz: &DisplayTz) -> String {
    if tz.utc {
        boss_engine_utils::iso8601::format_epoch_iso8601(epoch_s)
    } else {
        boss_engine_utils::format_local::format_local_epoch(epoch_s)
    }
}

/// Parse a `--since`/`--until` bound: an RFC3339 timestamp, or a
/// relative duration ago (`24h`, `7d`, `2w`) resolved against `now`.
pub(crate) fn parse_epoch_bound(input: &str, now: i64) -> Result<i64, CliError> {
    let trimmed = input.trim();
    if let Some(epoch) = boss_engine_utils::iso8601::parse_iso8601_lenient(trimmed) {
        return Ok(epoch);
    }
    let secs = boss_engine_utils::duration::parse_compact_duration_secs(trimmed).map_err(|_| {
        CliError::usage(format!(
            "could not parse {input:?} as a time bound: expected RFC3339 (e.g. 2026-07-01T00:00:00Z) \
             or a relative duration like 24h / 7d / 2w"
        ))
    })?;
    Ok(now.saturating_sub(i64::try_from(secs).unwrap_or(i64::MAX)))
}

pub(crate) fn resolve_window(since: &str, until: Option<&str>) -> Result<(i64, i64), CliError> {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    let since_epoch_s = parse_epoch_bound(since, now)?;
    let until_epoch_s = match until {
        Some(u) => parse_epoch_bound(u, now)?,
        None => now,
    };
    if until_epoch_s <= since_epoch_s {
        return Err(CliError::usage("--until must be after --since"));
    }
    Ok((since_epoch_s, until_epoch_s))
}

/// Format a stored epoch-seconds string for human output. Falls back to the
/// raw value when it does not parse as an `i64` (legacy non-epoch rows).
pub(crate) fn format_stored_epoch(raw: &str) -> String {
    let Ok(epoch_s) = raw.parse::<i64>() else {
        return raw.to_owned();
    };
    format_epoch(epoch_s, &resolve_display_tz(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_epoch_utc_is_zulu_iso8601() {
        let tz = resolve_display_tz(true);
        assert_eq!(format_epoch(0, &tz), "1970-01-01T00:00:00Z");
        assert_eq!(tz.label, "UTC");
    }

    #[test]
    fn format_epoch_local_has_civil_date_time_and_numeric_offset() {
        let tz = resolve_display_tz(false);
        let s = format_epoch(1_700_000_000, &tz);
        // Timezone-independent shape: `YYYY-MM-DDTHH:MM:SS±HH:MM`.
        let bytes = s.as_bytes();
        assert_eq!(s.len(), 25, "unexpected rendering {s:?}");
        assert_eq!(bytes[10], b'T');
        assert!(bytes[19] == b'+' || bytes[19] == b'-', "offset sign in {s:?}");
        assert_eq!(bytes[22], b':');
        assert_eq!(tz.label, "this host's local time");
    }

    #[test]
    fn format_stored_epoch_falls_back_for_non_integer_legacy_values() {
        assert_eq!(format_stored_epoch("not-an-epoch"), "not-an-epoch");
    }

    #[test]
    fn format_stored_epoch_uses_the_shared_local_renderer() {
        let raw = "1787115212";
        let expected = format_epoch(1_787_115_212, &resolve_display_tz(false));
        assert_eq!(format_stored_epoch(raw), expected);
    }

    #[test]
    fn parse_epoch_bound_accepts_relative_durations_case_insensitively() {
        let now = 2_000_000_000;
        assert_eq!(parse_epoch_bound("7d", now).unwrap(), now - 7 * 86_400);
        assert_eq!(parse_epoch_bound("2W", now).unwrap(), now - 2 * 604_800);
        assert_eq!(parse_epoch_bound("24H", now).unwrap(), now - 24 * 3_600);
    }

    #[test]
    fn parse_epoch_bound_accepts_seconds_minutes_and_compound_durations() {
        let now = 1_800_000_000;
        assert_eq!(parse_epoch_bound("90s", now).unwrap(), now - 90);
        assert_eq!(parse_epoch_bound("30m", now).unwrap(), now - 1_800);
        assert_eq!(parse_epoch_bound("1h30m", now).unwrap(), now - 5_400);
    }

    #[test]
    fn parse_epoch_bound_saturates_instead_of_overflowing() {
        assert_eq!(parse_epoch_bound("99999999999999999w", i64::MIN + 5).unwrap(), i64::MIN);
    }

    #[test]
    fn parse_epoch_bound_rejects_negative_counts() {
        assert!(parse_epoch_bound("-5h", 0).is_err());
    }

    #[test]
    fn parse_epoch_bound_accepts_rfc3339() {
        assert_eq!(parse_epoch_bound("2026-07-01T00:00:00Z", 0).unwrap(), 1_782_864_000);
    }

    #[test]
    fn parse_epoch_bound_rejects_unparseable_input() {
        let err = parse_epoch_bound("yesterday-ish", 0).unwrap_err();
        assert!(err.to_string().contains("could not parse"));
    }

    #[test]
    fn resolve_window_rejects_empty_or_reversed_ranges() {
        let err = resolve_window("0h", Some("0h")).unwrap_err();
        assert!(err.to_string().contains("--until must be after --since"));
    }
}
