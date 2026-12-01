//! Parse provider reset and retry-after phrasing from driver error text.
//!
//! All parsers are pure: relative durations need a caller-supplied `now`.
//! An unparseable reset is absent — these helpers never invent an instant.

use crate::duration::parse_compact_duration_secs;
use crate::iso8601::{parse_iso8601_lenient, parse_stored_timestamp};

/// Month abbreviations as Claude `/usage` prints them, in order.
const CLAUDE_MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Parse Claude's own reset phrasing — e.g. `"Aug 25 at 7pm (America/Chicago)"`
/// or `"Aug 19 at 3:40am (America/Chicago)"` — into an epoch instant.
///
/// The clause never states a year, so one is inferred: the stated
/// month/day/time is resolved in the stated zone, and if that instant is
/// more than a day in the past relative to `now_epoch_s` it is assumed to
/// mean next year rather than a year already gone — a reset window does
/// not describe the past.
pub fn parse_claude_reset_epoch(clause: &str, now_epoch_s: i64) -> Option<i64> {
    use crate::local_time::resolve_local_to_utc;
    use chrono::{Datelike, TimeZone};

    let clause = clause.trim().trim_end_matches(['.', ',', ';']);
    let (date_part, tz_part) = clause.rsplit_once('(')?;
    let tz: chrono_tz::Tz = tz_part.strip_suffix(')')?.trim().parse().ok()?;

    let (md, time_part) = date_part.trim().split_once(" at ")?;
    let (month_str, day_str) = md.trim().split_once(' ')?;
    let month = CLAUDE_MONTHS.iter().position(|m| *m == month_str)? as u32 + 1;
    let day: u32 = day_str.trim().parse().ok()?;

    let time_part = time_part.trim();
    let (hm, is_pm) = if let Some(s) = time_part.strip_suffix("am") {
        (s, false)
    } else {
        (time_part.strip_suffix("pm")?, true)
    };
    let (hour_str, minute_str) = hm.split_once(':').unwrap_or((hm, "0"));
    let mut hour: u32 = hour_str.trim().parse().ok()?;
    let minute: u32 = minute_str.trim().parse().ok()?;
    if hour == 0 || hour > 12 {
        return None;
    }
    if is_pm && hour != 12 {
        hour += 12;
    }
    if !is_pm && hour == 12 {
        hour = 0;
    }

    // The clause never states a year, so one is inferred using the
    // *local* (in-zone) "now" — `resolve_local_to_utc` below is what
    // then turns the inferred month/day/time into a UTC instant,
    // sharing the automation scheduler's DST gap/fold policy instead of
    // aborting the whole parse on `.single()` returning `None`.
    let now_local = tz.timestamp_opt(now_epoch_s, 0).single()?;
    let year = now_local.year();
    let naive = chrono::NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, 0)?;
    let this_year = resolve_local_to_utc(naive, tz)?;
    let resolved = if this_year < (now_local - chrono::Duration::days(1)).timestamp() {
        let naive_next = chrono::NaiveDate::from_ymd_opt(year + 1, month, day)?.and_hms_opt(hour, minute, 0)?;
        resolve_local_to_utc(naive_next, tz)?
    } else {
        this_year
    };
    Some(resolved)
}

/// Scan `text` for a retry-after duration in seconds.
///
/// Accepts compact durations (`8s`, `15m`, `52h32m50s`) after retry-after /
/// retry-delay / retry-in / resets-in wording, and a bare integer after
/// `Retry-After` (HTTP seconds). The first match wins. Unparseable input
/// yields `None`.
pub fn parse_retry_after_secs(text: &str) -> Option<u64> {
    scan_prefixed_duration(
        text,
        &[
            "retry-after",
            "retry after",
            "retrydelay",
            "retry delay",
            "retry in",
            "resets in",
            "reset in",
        ],
        true,
    )
}

/// Scan `text` for a provider reset instant.
///
/// Handles relative compact durations (`Resets in 52h32m50s`), labeled
/// `resets_at` / `resetsAt` epochs or RFC 3339 values, Claude's
/// clock-time-with-zone wording, and a bare RFC 3339 timestamp. Clock-time
/// prose without a timezone (for example Codex's `Try again at Oct 20th,
/// 2026 3:15 PM`) is unparseable and yields `None`.
pub fn parse_reset_epoch(text: &str, now_epoch_s: i64) -> Option<i64> {
    if let Some(secs) = scan_prefixed_duration(text, &["resets in", "reset in"], false) {
        return now_epoch_s.checked_add(i64::try_from(secs).ok()?);
    }
    if let Some(epoch) = scan_labeled_resets_at(text) {
        return Some(epoch);
    }
    if let Some(epoch) = scan_claude_reset(text, now_epoch_s) {
        return Some(epoch);
    }
    scan_rfc3339(text)
}

/// Reset epoch and retry-after duration parsed from the same text.
/// A relative duration populates both: retry-after is the duration, and
/// the reset instant is `now + duration` when that addition does not
/// overflow. An absolute reset does not invent a retry-after.
pub fn parse_reset_fields(text: &str, now_epoch_s: i64) -> (Option<i64>, Option<u64>) {
    let retry_after_secs = parse_retry_after_secs(text);
    let reset_epoch_s = parse_reset_epoch(text, now_epoch_s)
        .or_else(|| retry_after_secs.and_then(|secs| now_epoch_s.checked_add(i64::try_from(secs).ok()?)));
    (reset_epoch_s, retry_after_secs)
}

fn scan_prefixed_duration(text: &str, prefixes: &[&str], allow_bare_seconds: bool) -> Option<u64> {
    let lower = text.to_ascii_lowercase();
    for prefix in prefixes {
        let mut search_from = 0;
        while let Some(pos) = lower[search_from..].find(prefix) {
            let abs = search_from + pos + prefix.len();
            let rest = text[abs..].trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ':' || c == '=');
            if let Some(secs) = parse_leading_duration(rest, allow_bare_seconds) {
                return Some(secs);
            }
            search_from = abs.max(search_from + 1);
        }
    }
    None
}

fn parse_leading_duration(s: &str, allow_bare_seconds: bool) -> Option<u64> {
    let s = s.trim_start();
    let end = s.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(s.len());
    if end == 0 {
        return None;
    }
    let token = &s[..end];
    parse_compact_duration_secs(token).ok().or_else(|| {
        if allow_bare_seconds {
            token.parse::<u64>().ok().filter(|&n| n > 0)
        } else {
            None
        }
    })
}

fn scan_labeled_resets_at(text: &str) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    for label in ["resets_at", "resetsat"] {
        let mut search_from = 0;
        while let Some(pos) = lower[search_from..].find(label) {
            let abs = search_from + pos + label.len();
            let rest = text.get(abs..)?;
            let rest =
                rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || matches!(c, '=' | ':' | '"' | '\''));
            if let Some(epoch) = parse_labeled_instant(rest) {
                return Some(epoch);
            }
            search_from = abs.max(search_from + 1);
        }
    }
    None
}

fn parse_labeled_instant(rest: &str) -> Option<i64> {
    let token_end = rest
        .find(|c: char| c.is_ascii_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '}' | ']'))
        .unwrap_or(rest.len());
    // Codex formats the labeled epoch as `resets_at=1760968500: <message>`.
    // A trailing colon is a separator, not part of the instant. RFC 3339
    // tokens keep interior colons (`15:15:00`) because they are not trailing.
    let token = rest[..token_end].trim().trim_end_matches(':');
    if token.is_empty() {
        return None;
    }
    if let Ok(epoch) = token.parse::<i64>() {
        // Reject values that are more likely a duration than a Unix timestamp.
        if epoch.abs() >= 1_000_000_000 {
            return Some(epoch);
        }
        return None;
    }
    parse_iso8601_lenient(token).or_else(|| parse_stored_timestamp(token))
}

fn scan_claude_reset(text: &str, now_epoch_s: i64) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    let mut search_from = 0;
    while let Some(pos) = lower[search_from..].find("resets") {
        let abs = search_from + pos + "resets".len();
        let rest = text
            .get(abs..)?
            .trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ':');
        // Skip the relative "in …" form; that is handled above.
        if rest.len() >= 2 && rest[..2].eq_ignore_ascii_case("in") {
            search_from = abs.max(search_from + 1);
            continue;
        }
        if let Some(epoch) = parse_claude_reset_epoch(rest, now_epoch_s) {
            return Some(epoch);
        }
        search_from = abs.max(search_from + 1);
    }
    None
}

fn scan_rfc3339(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 19 <= bytes.len() {
        if bytes[i].is_ascii_digit()
            && bytes.get(i + 4) == Some(&b'-')
            && bytes.get(i + 7) == Some(&b'-')
            && matches!(bytes.get(i + 10), Some(b'T' | b't' | b' '))
        {
            let max_end = (i + 35).min(bytes.len());
            for end in (i + 19..=max_end).rev() {
                if let Some(epoch) = parse_iso8601_lenient(&text[i..end]) {
                    return Some(epoch);
                }
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn fixed_now() -> i64 {
        chrono::Utc.with_ymd_and_hms(2026, 8, 1, 0, 0, 0).unwrap().timestamp()
    }

    #[test]
    fn relative_compact_duration_sets_retry_after_and_reset() {
        let now = 1_764_000_000;
        let text = "RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 52h32m50s.";
        let (reset, retry) = parse_reset_fields(text, now);
        assert_eq!(retry, Some(189_170));
        assert_eq!(reset, Some(now + 189_170));
    }

    #[test]
    fn retry_after_compact_and_bare_seconds() {
        assert_eq!(parse_retry_after_secs("RetryDelay: 8s"), Some(8));
        assert_eq!(parse_retry_after_secs("Retry-After: 8"), Some(8));
        assert_eq!(parse_retry_after_secs("quota exceeded, retry in 20s"), Some(20));
    }

    #[test]
    fn labeled_epoch_and_rfc3339() {
        assert_eq!(parse_reset_epoch("resets_at=1760968500", 0), Some(1_760_968_500));
        assert_eq!(
            parse_reset_epoch(
                "codex_error_info=usage_limit_reached resets_at=1760968500: You've hit your usage limit.",
                0,
            ),
            Some(1_760_968_500)
        );
        assert_eq!(
            parse_reset_epoch("resetsAt: 2026-10-20T15:15:00Z", 0),
            Some(
                chrono::Utc
                    .with_ymd_and_hms(2026, 10, 20, 15, 15, 0)
                    .unwrap()
                    .timestamp()
            )
        );
    }

    #[test]
    fn claude_clock_with_zone_parses() {
        let epoch = parse_reset_epoch(
            "Usage limit reached · resets Aug 25 at 7pm (America/Chicago)",
            fixed_now(),
        )
        .expect("claude reset clause");
        use chrono::{Datelike, Timelike};
        let local = chrono_tz::America::Chicago.timestamp_opt(epoch, 0).single().unwrap();
        assert_eq!((local.year(), local.month(), local.day()), (2026, 8, 25));
        assert_eq!((local.hour(), local.minute()), (19, 0));
    }

    #[test]
    fn unparseable_clock_without_zone_is_absent() {
        assert_eq!(
            parse_reset_epoch("You've hit your usage limit. Try again at Oct 20th, 2026 3:15 PM.", 0),
            None
        );
    }

    #[test]
    fn unknown_timezone_drops_the_reset() {
        assert_eq!(parse_claude_reset_epoch("Aug 25 at 7pm (Not/AZone)", fixed_now()), None);
    }
}
