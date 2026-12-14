//! Shared CLI time-bound parsing into Unix epoch seconds.
use anyhow::{Context, Result};

/// Parse a `--since` / `--until` / `--updated-since` / `--created-since` bound
/// into whole Unix epoch seconds, delegating to
/// [`boss_log_files::parse_time_spec`] with a checked conversion.
///
/// When `date_end_of_day` is `true`, a date-only `YYYY-MM-DD` resolves to the
/// exclusive next-UTC-midnight second (`YYYY-MM-(DD+1)T00:00:00Z`), so
/// second-resolution `[since, until)` windows include the entire named day.
pub fn parse_time_spec_secs(value: &str, now_secs: i64, relative_is_past: bool, date_end_of_day: bool) -> Result<i64> {
    let now_ms = u128::try_from(now_secs)
        .context("reference timestamp must be non-negative")?
        .saturating_mul(1_000);
    let ms = boss_log_files::parse_time_spec(value, now_ms, relative_is_past, date_end_of_day)?;
    let secs = if date_end_of_day {
        ms.div_ceil(1_000)
    } else {
        ms / 1_000
    };
    i64::try_from(secs).with_context(|| format!("timestamp `{value}` out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_date_bounds_and_rejects_out_of_range() {
        let since = parse_time_spec_secs("2026-07-01", 2_000_000_000, true, false).unwrap();
        let until = parse_time_spec_secs("2026-07-01", 2_000_000_000, true, true).unwrap();
        assert_eq!(since, 1_782_864_000);
        assert_eq!(until, 1_782_950_400);
        assert!(parse_time_spec_secs("999999999999999999999999", 2_000_000_000, true, false).is_err());
    }
}
