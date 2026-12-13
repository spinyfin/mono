//! Typed provider quota / rate-limit signal shared by every agent driver.
//!
//! Recognises provider quota and rate-limit failures in driver error text and
//! describes them (kind, the provider's own message, reset instant,
//! retry-after). Callers map the signal onto [`WorkerErrorClass`].

use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use boss_engine_live_status_redact::redact_text;
use boss_engine_utils::iso8601::format_epoch_iso8601;
use boss_engine_utils::reset_time::parse_reset_fields;
use boss_engine_utils::string_clip::clip_to_bytes;

use crate::WorkerErrorClass;

/// A rate-limit wait at or below this duration stays on today's bounded
/// same-driver retry. Longer waits are classed as quota exhaustion because
/// the worker cannot usefully retry inside a typical recovery window.
pub const SHORT_RATE_LIMIT_MAX_RETRY_AFTER_SECS: u64 = 15 * 60;

const PROVIDER_MESSAGE_MAX_BYTES: usize = 4096;
const LAST_ERROR_LOG_TAIL_BYTES: u64 = 16 * 1024;
const LAST_ERROR_MAX_LINES: usize = 32;
const LAST_ERROR_MAX_BYTES: usize = 4096;

/// Whether the provider is reporting account/model quota exhaustion or a
/// short-window rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderLimitKind {
    QuotaExhausted,
    RateLimit,
}

/// A recognised provider quota or rate-limit failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderLimitSignal {
    pub kind: ProviderLimitKind,
    /// Provider's own message, verbatim (clipped, credentials dropped).
    pub provider_message: String,
    pub reset_epoch_s: Option<i64>,
    pub retry_after_secs: Option<u64>,
}

impl ProviderLimitSignal {
    /// Seconds until the provider will accept another request, preferring an
    /// explicit retry-after over `reset_epoch_s - now`.
    pub fn wait_secs(&self, now_epoch_s: i64) -> Option<u64> {
        if let Some(retry) = self.retry_after_secs {
            return Some(retry);
        }
        self.reset_epoch_s
            .map(|reset| u64::try_from(reset.saturating_sub(now_epoch_s)).unwrap_or(0))
    }

    /// Map the signal onto [`WorkerErrorClass`]. Quota exhaustion is always
    /// [`WorkerErrorClass::QuotaExhausted`]. A rate limit whose wait exceeds
    /// [`SHORT_RATE_LIMIT_MAX_RETRY_AFTER_SECS`] is also exhausted; a short
    /// or unspecified wait stays [`WorkerErrorClass::Transient`].
    pub fn worker_error_class(&self, now_epoch_s: i64) -> WorkerErrorClass {
        match self.kind {
            ProviderLimitKind::QuotaExhausted => WorkerErrorClass::QuotaExhausted,
            ProviderLimitKind::RateLimit => {
                if self
                    .wait_secs(now_epoch_s)
                    .is_some_and(|secs| secs > SHORT_RATE_LIMIT_MAX_RETRY_AFTER_SECS)
                {
                    WorkerErrorClass::QuotaExhausted
                } else {
                    WorkerErrorClass::Transient
                }
            }
        }
    }
}

/// Build a signal from `text`, parsing reset / retry-after with `now_epoch_s`.
pub fn signal_from_text(kind: ProviderLimitKind, text: &str, now_epoch_s: i64) -> ProviderLimitSignal {
    // Reset and retry-after come from the current error record only (its
    // line plus continuation lines), never from earlier records.
    let (reset_epoch_s, retry_after_secs) = parse_reset_fields(latest_error_record(text), now_epoch_s);
    ProviderLimitSignal {
        kind,
        provider_message: clip_to_bytes(&preferred_provider_message(text), PROVIDER_MESSAGE_MAX_BYTES),
        reset_epoch_s,
        retry_after_secs,
    }
}

/// Fatal-run error text naming the driver, the provider message, and the
/// reset instant when the provider gave one.
pub fn format_quota_terminal_detail(driver_name: &str, signal: &ProviderLimitSignal) -> String {
    let mut out = format!("{driver_name} quota exhausted: {}", signal.provider_message);
    if let Some(epoch) = signal.reset_epoch_s {
        out.push_str(" (resets at ");
        out.push_str(&format_epoch_iso8601(epoch));
        out.push(')');
    }
    out
}

/// A hard spawn/run-time refusal reported directly by a driver (hard rate
/// limit / quota refusal, auth failure, or credits exhausted) — never inferred
/// from a weekly-plan quota reading notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HardDriverRefusal {
    /// Short, credential-redacted explanation reported by the driver.
    pub reason: String,
    /// Provider-reported reset instant when present (hard rate limit / quota
    /// exhaustion); `None` for auth or credits refusals so the engine re-probes
    /// on its bounded recovery window.
    pub reset_epoch_s: Option<i64>,
}

const CREDIT_REFUSAL_MARKERS: &[&str] = &[
    "billing_error",
    "credit balance is too low",
    "credit balance too low",
    "insufficient_quota",
    "insufficient credits",
    "out of credits",
    "credits exhausted",
    "payment required",
];

const AUTH_REFUSAL_MARKERS: &[&str] = &[
    "authentication_error",
    "authentication error",
    "authentication_failed",
    "authentication failed",
    "invalid api key",
    "invalid_api_key",
    "invalid x-api-key",
    "could not resolve authentication",
    "not logged in",
    "login required",
    "oauth token",
    "token expired",
    "expired token",
    "unauthorized",
];

/// Whether `text` matches a provider authentication / sign-in failure marker
/// (distinct from quota exhaustion or credit balance exhaustion).
pub fn is_auth_refusal_text(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    contains_any(&lower, AUTH_REFUSAL_MARKERS) || has_status_token(&lower, "401")
}

/// Classify whether `text` from `driver_slug` at spawn or run time is a hard
/// driver refusal (hard rate limit, auth failure, or credits exhausted).
pub fn classify_hard_driver_refusal(driver_slug: &str, text: &str, now_epoch_s: i64) -> Option<HardDriverRefusal> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let registry = crate::DriverRegistry::default();
    if let Some(driver) = registry.get(driver_slug)
        && let Some(signal) = driver.extract_provider_limit(trimmed, now_epoch_s)
        && signal.worker_error_class(now_epoch_s) == WorkerErrorClass::QuotaExhausted
    {
        return Some(HardDriverRefusal {
            reason: signal.provider_message,
            reset_epoch_s: signal.reset_epoch_s,
        });
    }
    if let Some(auth_failure) = crate::classify_driver_auth_failure(driver_slug, trimmed) {
        return Some(HardDriverRefusal {
            reason: auth_failure.reason,
            reset_epoch_s: None,
        });
    }
    let lower = trimmed.to_ascii_lowercase();
    let is_credit = contains_any(&lower, CREDIT_REFUSAL_MARKERS) || has_status_token(&lower, "402");
    if !is_credit {
        return None;
    }
    let line = trimmed
        .lines()
        .map(str::trim)
        .find(|line| {
            let l = line.to_ascii_lowercase();
            contains_any(&l, CREDIT_REFUSAL_MARKERS) || has_status_token(&l, "402")
        })
        .unwrap_or(trimmed);
    let reason = clip_to_bytes(&redact_text(line), 256);
    Some(HardDriverRefusal {
        reason,
        reset_epoch_s: None,
    })
}

/// Bounded tail of a driver's private log with credentials and account
/// identifiers redacted in place. Prefers error-report lines when any are
/// present, and keeps the *newest* lines when the bound forces a cut.
pub fn last_error_lines_from_file(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len == 0 {
        return None;
    }
    if len > LAST_ERROR_LOG_TAIL_BYTES {
        file.seek(SeekFrom::End(-(LAST_ERROR_LOG_TAIL_BYTES as i64))).ok()?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let lossy = String::from_utf8_lossy(&buf);
    let text = if len > LAST_ERROR_LOG_TAIL_BYTES {
        lossy.split_once('\n').map(|(_, rest)| rest).unwrap_or(lossy.as_ref())
    } else {
        lossy.as_ref()
    };
    let records: Vec<Vec<String>> = split_records(text)
        .into_iter()
        .map(|record| {
            record
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(redact_text)
                .collect::<Vec<String>>()
        })
        .filter(|lines| !lines.is_empty())
        .collect();
    if records.is_empty() {
        return None;
    }
    let is_report = |lines: &Vec<String>| {
        let lower = lines[0].to_ascii_lowercase();
        lower.contains("errorreport.go") || lower.contains("agent executor error")
    };
    let chosen: Vec<&Vec<String>> = if records.iter().any(is_report) {
        records.iter().filter(|r| is_report(r)).collect()
    } else {
        records.iter().collect()
    };
    // Keep whole records, newest first, within the line and byte bounds.
    let mut picked: Vec<&Vec<String>> = Vec::new();
    let (mut lines_used, mut bytes_used) = (0usize, 0usize);
    for record in chosen.iter().rev() {
        let bytes = record.iter().map(|l| l.len() + 1).sum::<usize>();
        if lines_used + record.len() > LAST_ERROR_MAX_LINES
            || bytes_used + bytes > LAST_ERROR_MAX_BYTES + usize::from(!picked.is_empty())
        {
            if picked.is_empty() {
                // A single oversized newest record: keep its newest lines.
                let all: Vec<&String> = record.iter().collect();
                let start = all.len().saturating_sub(LAST_ERROR_MAX_LINES);
                return Some(tail_lines_within_bytes(&all[start..], LAST_ERROR_MAX_BYTES));
            }
            break;
        }
        lines_used += record.len();
        bytes_used += bytes;
        picked.push(record);
    }
    picked.reverse();
    let joined = picked
        .iter()
        .flat_map(|r| r.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    Some(clip_to_bytes(&joined, LAST_ERROR_MAX_BYTES))
}

/// Join as many of the newest `lines` as fit in `max_bytes`, in
/// chronological order. A single over-long newest line is clipped on a
/// UTF-8 boundary rather than dropped.
fn tail_lines_within_bytes(lines: &[&String], max_bytes: usize) -> String {
    let mut picked: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for line in lines.iter().rev() {
        let cost = line.len() + usize::from(!picked.is_empty());
        if used + cost > max_bytes {
            if picked.is_empty() {
                return clip_to_bytes(line, max_bytes);
            }
            break;
        }
        used += cost;
        picked.push(line.as_str());
    }
    picked.reverse();
    picked.join("\n")
}

pub use boss_engine_utils::has_status_token;

pub fn contains_any(lower: &str, markers: &[&str]) -> bool {
    markers.iter().any(|marker| lower.contains(marker))
}

/// The headline of the current error record, redacted: the first line of
/// the latest record that names a failure. Falls back to the redacted whole
/// text only after redaction, never the raw input.
fn preferred_provider_message(text: &str) -> String {
    let record = latest_error_record(text);
    let chosen = record
        .lines()
        .map(str::trim)
        .find(|line| has_failure_marker(&line.to_ascii_lowercase()))
        .unwrap_or_else(|| record.trim());
    redact_text(chosen)
}

fn has_failure_marker(lower: &str) -> bool {
    lower.contains("errorreport.go")
        || lower.contains("agent executor error")
        || lower.contains("resource_exhausted")
        || lower.contains("quota")
        || lower.contains("usage limit")
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || has_status_token(lower, "429")
}

/// glog prefix: `E0101 ` / `W0101 ` / `I0101 ` / `F0101 `.
fn has_glog_prefix(line: &str) -> bool {
    let b = line.as_bytes();
    b.len() > 5 && matches!(b[0], b'E' | b'W' | b'I' | b'F') && b[1..5].iter().all(u8::is_ascii_digit) && b[5] == b' '
}

/// A reset-only or retry-only clause that belongs to the preceding record.
fn is_reset_or_retry_clause(lower: &str) -> bool {
    [
        "retry-after",
        "retry after",
        "retry in",
        "retrydelay",
        "retry_delay",
        "reset",
        "your quota resets",
        "your limit resets",
        "quota resets",
        "quota will reset",
        "try again",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

/// Whether `raw` begins a new error record. Structure decides, not
/// keywords: a glog prefix, an error-report or executor-error line, or an
/// unindented headline that names a failure. Indented lines, JSON lines and
/// reset/retry clauses are continuations of the record above.
fn is_record_start(raw: &str) -> bool {
    let line = raw.trim();
    if line.is_empty() {
        return false;
    }
    let lower = line.to_ascii_lowercase();
    if has_glog_prefix(line) || lower.contains("errorreport.go") || lower.contains("agent executor error") {
        return true;
    }
    if raw.starts_with([' ', '\t']) || line.starts_with(['"', '{', '}', '[', ']']) || is_reset_or_retry_clause(&lower) {
        return false;
    }
    has_failure_marker(&lower)
}

/// Split `text` into records: leading continuation-only text (if any), then
/// one record per structural start line plus its continuation lines.
fn split_records(text: &str) -> Vec<&str> {
    let mut starts = vec![0usize];
    let mut offset = 0usize;
    for raw in text.split_inclusive('\n') {
        if offset > 0 && is_record_start(raw) {
            starts.push(offset);
        }
        offset += raw.len();
    }
    starts.push(text.len());
    starts
        .windows(2)
        .map(|w| &text[w[0]..w[1]])
        .filter(|r| !r.trim().is_empty())
        .collect()
}

/// The current (latest) error record in `text`: the latest structural record
/// that names a provider failure, including its continuation lines (such as
/// `Retry-After: 3600`, `resets Aug 25 at 7pm` or the rest of a pretty-printed
/// RPC body). Earlier records are never included, so kind, message and reset
/// are all derived from one record. Falls back to the whole trimmed text when
/// no record names a failure.
pub fn latest_error_record(text: &str) -> &str {
    split_records(text)
        .into_iter()
        .rev()
        .find(|record| has_failure_marker(&record.to_ascii_lowercase()))
        .unwrap_or(text)
        .trim()
}

/// Redact credentials and account identifiers from driver diagnostic text.
pub fn redact_diagnostic(text: &str) -> String {
    redact_text(text)
}

#[cfg(test)]
mod tests {
    #[test]
    fn auth_refusal_text_requires_auth_marker_or_status_token() {
        for text in [
            "HTTP 401",
            "401: rejected",
            "Unauthorized",
            "TOKEN EXPIRED",
            "login required",
        ] {
            assert!(super::is_auth_refusal_text(text), "{text}");
        }
        for text in [
            "",
            "  ",
            "HTTP 429 quota exhausted",
            "HTTP 402 payment required",
            "request 14012",
            "connection reset",
        ] {
            assert!(!super::is_auth_refusal_text(text), "{text}");
        }
    }

    use super::*;

    #[test]
    fn short_rate_limit_stays_transient() {
        let signal = signal_from_text(
            ProviderLimitKind::RateLimit,
            "rate_limit: too many requests. Retry-After: 8s",
            0,
        );
        assert_eq!(signal.retry_after_secs, Some(8));
        assert_eq!(signal.worker_error_class(0), WorkerErrorClass::Transient);
    }

    #[test]
    fn long_rate_limit_wait_is_quota_exhausted() {
        let signal = signal_from_text(ProviderLimitKind::RateLimit, "rate_limit. Resets in 52h32m50s", 0);
        assert_eq!(signal.worker_error_class(0), WorkerErrorClass::QuotaExhausted);
    }

    #[test]
    fn quota_kind_is_exhausted_regardless_of_wait() {
        let signal = signal_from_text(ProviderLimitKind::QuotaExhausted, "quota reached. Retry-After: 8s", 0);
        assert_eq!(signal.worker_error_class(0), WorkerErrorClass::QuotaExhausted);
    }

    #[test]
    fn credential_bearing_quota_line_is_redacted_not_persisted() {
        let signal = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "usage limit reached; api_key=sk-secret-value-12345",
            0,
        );
        assert!(
            !signal.provider_message.contains("sk-secret"),
            "{}",
            signal.provider_message
        );
        assert!(signal.provider_message.contains("usage limit reached"));
    }

    #[test]
    fn token_assignments_and_emails_are_redacted() {
        let text = "quota reached for bob@example.com refresh_token=abcdef12345 id_token: qwertyuiop";
        let msg = signal_from_text(ProviderLimitKind::QuotaExhausted, text, 0).provider_message;
        for leaked in ["bob@example.com", "abcdef12345", "qwertyuiop"] {
            assert!(!msg.contains(leaked), "{msg}");
        }
    }

    #[test]
    fn task_prefixed_words_survive_redaction() {
        let msg = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "quota reached on task-runner disk-queue",
            0,
        )
        .provider_message;
        assert_eq!(msg, "quota reached on task-runner disk-queue");
    }

    #[test]
    fn retry_after_on_continuation_line_is_parsed() {
        let signal = signal_from_text(
            ProviderLimitKind::RateLimit,
            "rate_limit: too many requests\nRetry-After: 3600",
            0,
        );
        assert_eq!(signal.retry_after_secs, Some(3600));
        assert_eq!(signal.worker_error_class(0), WorkerErrorClass::QuotaExhausted);
    }

    #[test]
    fn relative_and_absolute_reset_on_continuation_line_are_parsed() {
        let relative = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "Usage limit reached\nResets in 3h",
            0,
        );
        assert_eq!(relative.reset_epoch_s, Some(3 * 3600));
        assert_eq!(relative.worker_error_class(0), WorkerErrorClass::QuotaExhausted);
        let absolute = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "Usage limit reached\nresets Aug 25 at 7pm (America/Chicago)",
            NOW_2026,
        );
        // 2026-08-25 19:00 CDT (UTC-5) = 2026-08-26 00:00 UTC.
        assert_eq!(absolute.reset_epoch_s, Some(1_787_702_400), "{absolute:?}");
        assert_eq!(absolute.worker_error_class(NOW_2026), WorkerErrorClass::QuotaExhausted);
    }

    /// 2026-01-01T00:00:00Z.
    const NOW_2026: i64 = 1_767_225_600;

    #[test]
    fn headline_with_quota_continuation_keeps_headline_and_reset() {
        let signal = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "Usage limit reached\nYour quota resets in 3h",
            0,
        );
        assert_eq!(signal.provider_message, "Usage limit reached");
        assert_eq!(signal.reset_epoch_s, Some(3 * 3600));
    }

    #[test]
    fn log_tail_keeps_continuation_lines_of_error_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agy.log");
        std::fs::write(
            &path,
            "I0101 12:00:00 starting\nE0101 12:00:01 errorreport.go:9 agent executor error: rate_limit exceeded\n  Retry-After: 3600\n",
        )
        .unwrap();
        let tail = last_error_lines_from_file(&path).unwrap();
        assert!(tail.contains("Retry-After: 3600"), "{tail}");
        assert!(!tail.contains("starting"), "{tail}");
        let signal = signal_from_text(ProviderLimitKind::RateLimit, &tail, 0);
        assert_eq!(signal.retry_after_secs, Some(3600));
    }

    #[test]
    fn earlier_records_do_not_lend_reset_fields() {
        let signal = signal_from_text(
            ProviderLimitKind::QuotaExhausted,
            "quota reached. Resets in 3h\nerrorreport.go:9 quota exhausted",
            0,
        );
        assert_eq!(signal.reset_epoch_s, None);
    }

    #[test]
    fn log_tail_keeps_newest_lines_and_redacts_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agy.log");
        let mut body = String::new();
        for i in 0..200 {
            body.push_str(&format!(
                "errorreport.go:1 agent executor error: retry {i} {}\n",
                "x".repeat(60)
            ));
        }
        body.push_str(
            "errorreport.go:9 agent executor error: RESOURCE_EXHAUSTED quota reached. Resets in 3h token=abcdefgh\n",
        );
        std::fs::write(&path, body).unwrap();
        let tail = last_error_lines_from_file(&path).unwrap();
        assert!(tail.len() <= LAST_ERROR_MAX_BYTES);
        assert!(tail.ends_with("Resets in 3h <redacted>"), "{tail}");
        let signal = signal_from_text(ProviderLimitKind::QuotaExhausted, &tail, 0);
        assert!(signal.provider_message.contains("RESOURCE_EXHAUSTED"));
        assert_eq!(signal.reset_epoch_s, Some(3 * 3600));
    }

    #[test]
    fn classify_hard_driver_refusal_detects_credits_auth_and_hard_rate_limits() {
        let now = NOW_2026;
        let credits = classify_hard_driver_refusal(
            "claude",
            "API Error: 402 billing_error: Your credit balance is too low to access the Anthropic API",
            now,
        )
        .expect("credits exhaustion must classify as a hard refusal");
        assert!(
            credits.reason.to_ascii_lowercase().contains("credit balance"),
            "{credits:?}"
        );
        assert_eq!(credits.reset_epoch_s, None);

        let auth = classify_hard_driver_refusal(
            "claude",
            "authentication_error: invalid x-api-key (401 Unauthorized)",
            now,
        )
        .expect("auth failure must classify as a hard refusal");
        assert!(auth.reason.to_ascii_lowercase().contains("authentication"), "{auth:?}");
        assert_eq!(auth.reset_epoch_s, None);

        let oauth = classify_hard_driver_refusal("claude", "OAuth token has expired. Please obtain a new token.", now)
            .expect("expired oauth token must classify as a hard refusal");
        assert!(oauth.reason.to_ascii_lowercase().contains("oauth"), "{oauth:?}");

        let quota = classify_hard_driver_refusal("claude", "You've hit your limit · resets in 3h", now)
            .expect("hard quota limit must classify as a hard refusal");
        assert_eq!(quota.reset_epoch_s, Some(now + 3 * 3600));
    }

    #[test]
    fn codex_and_grok_auth_rejections_are_hard_refusals() {
        for (driver, errors) in [
            (
                "codex",
                &[
                    "unexpected status 401",
                    "401 Unauthorized",
                    "your refresh token was already used",
                    "your refresh token has already been used",
                ][..],
            ),
            ("grok", &["Error code: 401", "HTTP 401", "authentication failed"][..]),
        ] {
            for error in errors {
                let refusal = classify_hard_driver_refusal(driver, error, 1000).expect(error);
                assert_eq!(refusal.reset_epoch_s, None);
            }
        }
    }

    #[test]
    fn classify_hard_driver_refusal_ignores_short_rate_limits_and_ordinary_errors() {
        let now = NOW_2026;
        assert_eq!(
            classify_hard_driver_refusal("claude", "429 rate_limit_error retry after 8 seconds", now),
            None
        );
        assert_eq!(
            classify_hard_driver_refusal("claude", "process exited with status 1: connection reset by peer", now),
            None
        );
        assert_eq!(classify_hard_driver_refusal("claude", "", now), None);
    }
}
