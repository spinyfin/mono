//! Compact human-readable duration formatting shared across `bossctl` subcommands.

/// Format a non-negative duration in seconds as a single largest unit bucket
/// (`s`, `m`, `h`, or `d`). Negative values are clamped to `0s`.
pub(crate) fn format_compact_duration(elapsed_secs: i64) -> String {
    let secs = elapsed_secs.max(0);
    if secs >= 86_400 {
        format!("{}d", secs / 86_400)
    } else if secs >= 3_600 {
        format!("{}h", secs / 3_600)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::format_compact_duration;

    #[test]
    fn formats_seconds_minutes_hours_days_and_clamps_negatives() {
        assert_eq!(format_compact_duration(-10), "0s");
        assert_eq!(format_compact_duration(0), "0s");
        assert_eq!(format_compact_duration(59), "59s");
        assert_eq!(format_compact_duration(60), "1m");
        assert_eq!(format_compact_duration(3_599), "59m");
        assert_eq!(format_compact_duration(3_600), "1h");
        assert_eq!(format_compact_duration(86_399), "23h");
        assert_eq!(format_compact_duration(86_400), "1d");
        assert_eq!(format_compact_duration(12 * 86_400), "12d");
    }
}
