//! Shared local-time rendering for human CLI output.
//!
//! Each timestamp is converted with `localtime_r` (via
//! [`boss_engine_utils::format_local`]), so a value on the other side of a
//! DST transition from "now" still uses the offset that applied at that
//! instant. Pass `--utc` for Zulu ISO-8601.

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

/// Calendar date of a UTC-midnight epoch, `YYYY-MM-DD`. Coordinator day
/// rows are keyed on midnight UTC, so the date is independent of `--utc`.
pub(crate) fn format_utc_day(epoch_s: i64) -> String {
    boss_engine_utils::iso8601::format_epoch_iso8601(epoch_s)
        .chars()
        .take(10)
        .collect()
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
    fn format_utc_day_is_the_iso_date() {
        assert_eq!(format_utc_day(0), "1970-01-01");
        assert_eq!(format_utc_day(1_790_035_200), "2026-09-22");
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
}
